//! Matrix cross-signing and Secret Storage setup and reset (ADR 0152).

use std::sync::Arc;

use axon_core::encryption_recovery::{
    EncryptionRecoveryCommand as Command, EncryptionRecoveryError as Error,
    EncryptionRecoveryResult as Outcome,
};
use axum::{extract::State, http::header};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::CredentialChange;
use crate::extract::{Json, Path};
use crate::lifecycle::AccountLifecycle;
use crate::response::{ApiError, ApiResponse};

#[derive(Deserialize, ToSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum EncryptionRecoveryRequest {
    Setup,
    PrepareReset {
        /// The `revision` of the backup coverage report the user reviewed.
        /// With it, every later step is refused with `backup_changed` if the
        /// backups no longer match that report. Omit to reset without one.
        backup_revision: Option<String>,
    },
    ConfirmReset {
        flow_id: Uuid,
    },
    Authenticate {
        flow_id: Uuid,
        /// Required for a password challenge. Omit after approving an OAuth challenge.
        password: Option<String>,
    },
    Cancel {
        flow_id: Uuid,
    },
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EncryptionRecoveryResponse {
    ConfirmReset {
        flow_id: Uuid,
    },
    Password {
        flow_id: Uuid,
    },
    #[serde(rename = "oauth")]
    OAuth {
        flow_id: Uuid,
        approval_url: String,
    },
    Complete {
        /// Save this recovery key now. It is returned only in this response.
        recovery_key: String,
    },
    Cancelled,
}

impl From<Outcome> for EncryptionRecoveryResponse {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::ConfirmReset { flow_id } => Self::ConfirmReset { flow_id },
            Outcome::Password { flow_id } => Self::Password { flow_id },
            Outcome::OAuth {
                flow_id,
                approval_url,
            } => Self::OAuth {
                flow_id,
                approval_url,
            },
            Outcome::Complete { recovery_key } => Self::Complete { recovery_key },
            Outcome::Cancelled => Self::Cancelled,
        }
    }
}

/// Set up or reset Matrix encryption recovery
///
/// Setup creates keys only when absent, or enables recovery for an existing
/// identity this device fully controls. Prepare reset creates a confirmation
/// flow. Confirm reset can replace cross-signing and delete all homeserver room
/// key backup versions. Respond to a password or OAuth challenge with the
/// authenticate action. Waiting steps expire after five minutes.
/// A completed response delivers the new recovery key once.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/encryption/recovery",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    request_body = EncryptionRecoveryRequest,
    responses(
        (status = 200, description = "Confirmation, authentication challenge, completion, or cancellation", body = ApiResponse<EncryptionRecoveryResponse>,
            headers(("Cache-Control" = String, description = "no-store"))),
        (status = 400, description = "Invalid request or wrong action for this flow", body = crate::response::ErrorResponse),
        (status = 403, description = "Recent sign-in required or Matrix authentication failed. Code `approval_not_received` means no browser approval arrived for this account and nothing was changed", body = crate::response::ErrorResponse),
        (status = 404, description = "No such account or pending step", body = crate::response::ErrorResponse),
        (status = 409, description = "Account, identity, backup, or flow state conflicts with this action. Code `backup_changed` means the backups no longer match the given revision; read the coverage again and start over with `prepare_reset`", body = crate::response::ErrorResponse,
            headers(("Retry-After" = u32, description = "Seconds until a waiting recovery step expires, when applicable"))),
        (status = 413, description = "Request body exceeds 10 KiB", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal storage or service failure", body = crate::response::ErrorResponse),
        (status = 502, description = "Homeserver failure or timeout. Code `backup_check_failed` means the given revision could not be checked and nothing was reset; the waiting step is gone, so start over with `prepare_reset`", body = crate::response::ErrorResponse),
        (status = 503, description = "Account is busy", body = crate::response::ErrorResponse),
    ),
    tag = "accounts",
)]
pub async fn change_encryption_recovery(
    State(lifecycle): State<Arc<dyn AccountLifecycle>>,
    Path(account_id): Path<Uuid>,
    CredentialChange(token): CredentialChange,
    request: Result<Json<EncryptionRecoveryRequest>, ApiError>,
) -> Result<
    (
        [(header::HeaderName, &'static str); 1],
        ApiResponse<EncryptionRecoveryResponse>,
    ),
    ApiError,
> {
    // Deserialization errors can quote a rejected field or value.
    let Json(request) = request.map_err(|error| match error.diagnostics().0 {
        413 => ApiError::payload_too_large("request body too large"),
        _ => ApiError::bad_request("invalid encryption recovery request"),
    })?;
    let command = match request {
        EncryptionRecoveryRequest::Setup => Command::Setup,
        EncryptionRecoveryRequest::PrepareReset { backup_revision } => {
            Command::PrepareReset { backup_revision }
        }
        EncryptionRecoveryRequest::ConfirmReset { flow_id } => Command::ConfirmReset(flow_id),
        EncryptionRecoveryRequest::Authenticate { flow_id, password } => {
            if password.as_ref().is_some_and(String::is_empty) {
                return Err(ApiError::bad_request("password is empty"));
            }
            Command::Authenticate { flow_id, password }
        }
        EncryptionRecoveryRequest::Cancel { flow_id } => Command::Cancel(flow_id),
    };
    let outcome = lifecycle
        .change_encryption_recovery(account_id, token.session_id, command)
        .await
        .map_err(api_error)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        ApiResponse::new(outcome.into()),
    ))
}

pub(super) fn api_error(error: Error) -> ApiError {
    match error {
        Error::AccountNotFound => ApiError::not_found("account not found"),
        Error::AccountBusy => {
            ApiError::service_unavailable("account is busy; retry shortly").with_retry_after(5)
        }
        Error::AccountInactive => ApiError::conflict("account is not active"),
        Error::FlowNotFound => ApiError::not_found("pending encryption recovery step not found"),
        Error::FlowInProgress { retry_after } => {
            ApiError::conflict("an encryption recovery step is waiting for input")
                .with_retry_after(retry_after)
        }
        Error::WrongStep => {
            ApiError::bad_request("action or authentication does not match the pending step")
        }
        Error::SecretStorageExists => ApiError::conflict("Secret Storage is already configured"),
        Error::UnavailableIdentity => {
            ApiError::conflict("the required cross-signing identity is unavailable")
        }
        Error::IdentityChanged => {
            ApiError::conflict("the cross-signing identity changed; start again")
        }
        Error::ResetIncomplete => {
            ApiError::conflict("the cross-signing identity was not replaced; start again")
        }
        Error::BackupUnavailable => {
            ApiError::conflict("this device cannot use the existing key backup")
        }
        Error::BackupChanged => ApiError::backup_changed(),
        Error::BackupCheckFailed => ApiError::backup_check_failed(),
        Error::UnsupportedAuthentication => {
            ApiError::conflict("homeserver requires an unsupported authentication flow")
        }
        Error::AuthenticationFailed => ApiError::forbidden("Matrix authentication failed"),
        Error::ApprovalNotReceived => ApiError::approval_not_received(),
        Error::Upstream => ApiError::bad_gateway(
            "encryption recovery did not complete; check the account before trying again",
        ),
        Error::Internal => ApiError::internal(),
    }
}
