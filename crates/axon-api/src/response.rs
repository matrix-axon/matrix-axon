//! The shared JSON envelope every `/v1/` handler returns.
//!
//! Success bodies are `{ "data": <T> }` ([`ApiResponse`]); error bodies are
//! `{ "error": { "code", "message" } }` ([`ApiError`]). Handlers return
//! `Result<ApiResponse<T>, ApiError>` and the [`IntoResponse`] impls here pick
//! the status code and serialize the body, so every route is consistent.
//!
//! One success body carries fields beside `data`: `GET /v1/rooms`'s
//! [`RoomListResponse`] (ADR 0134), which keeps `data` the room array every
//! existing client reads. Its impl lives here too, so every success body is
//! serialized in this module.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use utoipa::ToSchema;

use crate::dto::RoomListResponse;

/// Success envelope: a 2xx body is always `{ "data": <T> }`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApiResponse<T> {
    /// The route-specific payload.
    pub data: T,
}

impl<T> ApiResponse<T> {
    /// Wrap a payload in the success envelope.
    pub fn new(data: T) -> Self {
        Self { data }
    }
}

impl<T: Serialize> IntoResponse for ApiResponse<T> {
    fn into_response(self) -> Response {
        Json(self).into_response()
    }
}

impl IntoResponse for RoomListResponse {
    fn into_response(self) -> Response {
        Json(self).into_response()
    }
}

/// The error body shape: a machine-readable `code` and a human-readable
/// `message`, nested under `error`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    /// Stable, machine-readable code, e.g. `not_found`, `bad_request`.
    pub code: String,
    /// Human-readable explanation. Safe to surface to a developer; never carries
    /// internal error detail for `internal` errors.
    pub message: String,
}

/// The error envelope: `{ "error": { "code", "message" } }`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorResponse {
    /// The error detail.
    pub error: ErrorBody,
}

/// The `409` body of an event send (ADR 0136 decision 7): the error envelope,
/// plus the users whose identity changed for `verified_user_changed_identity`.
///
/// Codes: `cross_signing_not_set_up` (the account has no cross-signing
/// identity; set it up in another client) and `own_device_not_cross_signed`
/// (verify Axon's device or enter the recovery key) can only occur while the
/// account excludes insecure devices, as can `verified_user_changed_identity`
/// (withdraw verification of `user_ids`, or verify them again, then retry).
/// A route may document other `409` codes that carry no `user_ids`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SendConflictResponse {
    /// The error detail.
    pub error: ErrorBody,
    /// Present only for `verified_user_changed_identity`: the previously
    /// verified users whose identity changed, sorted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_ids: Option<Vec<String>>,
}

/// The `409` body of an image-pack edit (ADR 0156 section 5): the error
/// envelope, plus the shortcodes it is about.
///
/// Codes: `image_pack_shortcode_taken` (they name other images; send `replace`
/// to take them) and `image_pack_shortcode_missing` (they were to be renamed,
/// and the pack no longer has them; read it again).
#[derive(Debug, Serialize, ToSchema)]
pub struct ImagePackConflictResponse {
    /// The error detail.
    pub error: ErrorBody,
    pub shortcodes: Vec<String>,
}

/// An API error: the wire body plus the HTTP status to send it with. Construct
/// via the helpers; a bare [`StoreError`](axon_store::StoreError) converts into a
/// logged `500`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    body: ErrorResponse,
    /// Seconds for a `Retry-After` header, on a retryable error that names a
    /// wait.
    retry_after: Option<u32>,
    /// Internal delivery evidence. The public error still describes the cause.
    send_rejected: bool,
    /// Beside `error` in the body, as [`SendConflictResponse::user_ids`].
    user_ids: Option<Vec<String>>,
    /// Beside `error` in the body, as [`ImagePackConflictResponse::shortcodes`].
    shortcodes: Option<Vec<String>>,
}

impl ApiError {
    /// The wire error alone, for a batch that reports one per item.
    pub(crate) fn into_body(self) -> ErrorBody {
        self.body.error
    }

    /// Secret-safe structured diagnostics; messages can contain private input.
    pub(crate) fn diagnostics(&self) -> (u16, &str) {
        (self.status.as_u16(), &self.body.error.code)
    }

    pub(crate) fn reject_send(mut self) -> Self {
        self.send_rejected = true;
        self
    }

    pub(crate) fn send_rejected(&self) -> bool {
        self.send_rejected
    }

    // Only the statuses the current endpoints raise have named constructors
    // below. Others (401/403 with auth, 409, 422, 503, …) slot in as one-line
    // wrappers over this private `new` as the API surface grows — the wire shape
    // and `IntoResponse` stay unchanged.
    fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: ErrorResponse {
                error: ErrorBody {
                    code: code.to_owned(),
                    message: message.into(),
                },
            },
            retry_after: None,
            send_rejected: false,
            user_ids: None,
            shortcodes: None,
        }
    }

    /// Ask the caller to wait `seconds` before retrying, as a `Retry-After`
    /// header.
    pub(crate) fn with_retry_after(mut self, seconds: u32) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// `404 Not Found` — the addressed resource does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// `400 Bad Request` — a malformed parameter (e.g. an undecodable cursor).
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    /// `400 Bad Request` — `PUT /v1/push/registrations` named a provider this
    /// server does not register. Web Push is that case.
    pub fn push_provider_unsupported() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "push_provider_unsupported",
            "provider must be apns or fcm",
        )
    }

    /// `400 Bad Request` — APNs needs `sandbox` or `production`, and FCM must
    /// omit `environment`.
    pub fn push_environment_invalid() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "push_environment_invalid",
            "apns environment must be sandbox or production, and fcm must omit it",
        )
    }

    /// `400 Bad Request` — an expiring access token whose session has no live
    /// refresh token. The client refreshes and repeats the PUT with the new
    /// access token, which carries the refresh token's session id.
    pub fn push_session_refresh_required() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "push_session_refresh_required",
            "Refresh this session, then register again with the new access token.",
        )
    }

    /// `401 Unauthorized` — the supplied credentials were rejected.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    /// `403 Forbidden` — the operation isn't permitted (e.g. editing a message
    /// the account didn't author).
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    /// `403 Forbidden` — the management API is switched off in this server's
    /// configuration (`[server] management_api = false`, ADR 0109). A distinct
    /// code so a client can say the operator disabled it, instead of treating
    /// it as a permission the caller lacks.
    pub fn management_disabled() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "management_disabled",
            "The management API is disabled on this server.",
        )
    }

    /// `403 Forbidden` — a credential change needs a non-expiring token or a
    /// session whose interactive sign-in was recent (ADR 0109). The distinct
    /// code tells a client to run its sign-in flow again and retry, which a
    /// plain `forbidden` would not.
    pub fn recent_sign_in_required() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "recent_sign_in_required",
            "Sign in again to confirm it is you, then retry.",
        )
    }

    /// `409 Conflict` — the removal would leave this instance with no way to
    /// sign in (ADR 0109). Nothing was changed; the same request with
    /// `allow_lockout=true` goes ahead.
    pub fn last_credential() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "last_credential",
            "This is the last way to sign in to this server. Removing it locks you out \
             unless you have command-line access to the server.",
        )
    }

    /// `409 Conflict` — an identity bind cannot be started as this server is
    /// configured (ADR 0109): OAuth is off, or the provider is not enabled for
    /// browser sign-in. Retrying changes nothing; the operator has to.
    pub fn bind_unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "bind_unavailable", message)
    }

    /// `409 Conflict` — a reset was tied to a backup coverage report, and the
    /// backups have changed since (ADR 0152). The distinct code tells a client
    /// to read the coverage again and ask the user again.
    pub(crate) fn backup_changed() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "backup_changed",
            "The room-key backups changed since they were checked. Check them again.",
        )
    }

    /// `502 Bad Gateway` — the check behind [`Self::backup_changed`] could not
    /// be made (ADR 0152). The distinct code tells a client that nothing was
    /// reset, which a plain `502` from a recovery step does not.
    pub(crate) fn backup_check_failed() -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "backup_check_failed",
            "Could not check whether the room-key backups changed. Nothing was reset.",
        )
    }

    /// `403 Forbidden` — no browser approval arrived for the account whose
    /// recovery is being changed (ADR 0152). The distinct code tells a client
    /// that nothing changed, and that another account may have been approved.
    pub(crate) fn approval_not_received() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "approval_not_received",
            "The homeserver received no approval for this account. Nothing was changed.",
        )
    }

    pub(crate) fn roles_unavailable() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "roles_unavailable",
            "Cannot filter by level while room roles are unavailable",
        )
    }

    /// `409 Conflict` — the request collides with the resource's current state
    /// (e.g. logging in an account that is already active).
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    /// `409 Conflict` — a vote in, or an end of, a poll that has closed (ADR 0155
    /// section 7). Nothing was sent, so a tracked send gives up its receipt.
    pub(crate) fn poll_closed() -> Self {
        Self::new(StatusCode::CONFLICT, "poll_closed", "The poll has closed.").reject_send()
    }

    pub(crate) fn message_send_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "message_send_not_found",
            "Message send receipt not found.",
        )
    }

    pub(crate) fn send_outcome_unconfirmed() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "send_outcome_unconfirmed",
            "The earlier send has no confirmed outcome yet.",
        )
    }

    /// `502 Bad Gateway` — the upstream homeserver rejected or failed the request.
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "bad_gateway", message)
    }

    /// `422 Unprocessable Entity` — an encrypted attachment arrived intact but
    /// would not decrypt (issue #359).
    ///
    /// Not a `502`: the homeserver served exactly what was asked of it, and the
    /// failure is ours to report, not its fault. Not a `500` either — nothing
    /// is broken, the ciphertext simply does not match its `hashes.sha256` or
    /// its descriptor is malformed. `422` says the request was well-formed and
    /// the referenced entity could not be processed, which is precisely the
    /// case, and the distinct `media_undecryptable` code lets a client say so
    /// as fact and suppress a retry that can never succeed.
    pub fn media_undecryptable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "media_undecryptable",
            message,
        )
    }

    /// `504 Gateway Timeout` — a send mutation didn't complete within its
    /// configured timeout (ADR 0030 decision #4, issue #241): the SDK gateway
    /// call is still outstanding, not rejected. Distinct from `bad_gateway`
    /// (502, a homeserver response we got and didn't like).
    pub fn gateway_timeout(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "gateway_timeout", message)
    }

    /// `413 Payload Too Large` — the resource exceeds a configured size limit and
    /// is refused. A terminal condition (retrying will not help).
    pub fn payload_too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
    }

    pub(crate) fn preview_too_large() -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "preview_too_large",
            "preview metadata exceeds the 32768-byte aggregate limit",
        )
    }

    /// `416 Range Not Satisfiable` — the requested `Range` falls entirely
    /// outside the resource's length. The caller still needs to attach a
    /// `Content-Range: bytes */<len>` header (and the usual media headers) to
    /// the returned response; this only builds the shared JSON body.
    pub fn range_not_satisfiable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "range_not_satisfiable",
            message,
        )
    }

    /// `429 Too Many Requests` — the caller exceeded a rate limit (M14b's
    /// `/v1/oauth/*` guard); retrying immediately will not help.
    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "too_many_requests", message)
    }

    /// `503 Service Unavailable` — the account isn't reachable right now (e.g. its
    /// homeserver is down); the caller should retry.
    pub fn service_unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            message,
        )
    }

    /// `500 Internal Server Error` with a generic message; the real cause is
    /// logged, never returned.
    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal server error",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = match (self.user_ids, self.shortcodes) {
            (None, Some(shortcodes)) => (
                self.status,
                Json(ImagePackConflictResponse {
                    error: self.body.error,
                    shortcodes,
                }),
            )
                .into_response(),
            (Some(user_ids), _) => (
                self.status,
                Json(SendConflictResponse {
                    error: self.body.error,
                    user_ids: Some(user_ids),
                }),
            )
                .into_response(),
            (None, None) => (self.status, Json(self.body)).into_response(),
        };
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

impl From<axon_store::StoreError> for ApiError {
    fn from(err: axon_store::StoreError) -> Self {
        // The store error can carry SQL detail; log it, return a generic body.
        tracing::error!(error = %err, "store error serving request");
        ApiError::internal()
    }
}

impl From<crate::sender::SendError> for ApiError {
    fn from(err: crate::sender::SendError) -> Self {
        use crate::sender::SendError;
        match err {
            SendError::Rejected(error) => ApiError::from(*error).reject_send(),
            SendError::RateLimited(wait) => {
                let error = ApiError::too_many_requests("the homeserver rate limited the send");
                match wait {
                    Some(seconds) => error.with_retry_after(seconds),
                    None => error,
                }
            }
            SendError::EventTooLarge => ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "event_too_large",
                "message exceeds the event size budget; shorten text or remove formatting/previews",
            ),
            SendError::PreviewsChanged => ApiError::new(
                StatusCode::CONFLICT,
                "previews_changed",
                "the message's link previews changed since this edit began; reload it and edit again",
            ),
            SendError::PushRulesChanged => ApiError::new(
                StatusCode::CONFLICT,
                "push_rules_changed",
                "the account's push rules changed during the write; read the settings again",
            ),
            SendError::ImagePack(err) => ApiError::image_pack(err),
            SendError::NotFound(msg) => ApiError::not_found(msg),
            SendError::NoEvents => ApiError::new(
                StatusCode::CONFLICT,
                "no_events",
                "the server holds no events for this room, so there is nothing to mark read",
            ),
            SendError::Internal(msg) => {
                tracing::error!(error = %msg, "internal error serving request");
                ApiError::internal()
            }
            SendError::Forbidden(msg) => ApiError::forbidden(msg),
            SendError::Unavailable(msg) => ApiError::service_unavailable(msg),
            SendError::Invalid(msg) => ApiError::bad_request(msg),
            SendError::Upstream(msg) => ApiError::bad_gateway(msg),
            SendError::Timeout(msg) => ApiError::gateway_timeout(msg),
            SendError::TrustRefused(refusal) => ApiError::send_trust_refused(refusal),
        }
    }
}

impl ApiError {
    /// An image-pack change that was refused (ADR 0156 section 5). Nothing was
    /// written.
    fn image_pack(err: axon_core::image_pack::edit::PackError) -> Self {
        use axon_core::image_pack::edit::PackError;
        let message = err.to_string();
        let (code, shortcodes) = match err {
            PackError::Invalid(_) => return Self::bad_request(message),
            PackError::TooLarge(_) => {
                return Self::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "image_pack_too_large",
                    message,
                )
            }
            PackError::ShortcodesTaken(shortcodes) => ("image_pack_shortcode_taken", shortcodes),
            PackError::ShortcodesMissing(shortcodes) => {
                ("image_pack_shortcode_missing", shortcodes)
            }
        };
        let mut error = Self::new(StatusCode::CONFLICT, code, message);
        error.shortcodes = Some(shortcodes);
        error
    }

    /// `409 Conflict` for a send the account's insecure-device exclusion
    /// refused (ADR 0136 decision 7). See [`SendConflictResponse`].
    fn send_trust_refused(refusal: axon_core::insecure_devices::SendTrustRefusal) -> Self {
        use axon_core::insecure_devices::SendTrustRefusal;
        let message = match &refusal {
            SendTrustRefusal::CrossSigningNotSetUp => {
                "This account has no cross-signing identity, which excluding insecure devices requires. Set up cross-signing in another client, then retry. Nothing was sent."
            }
            SendTrustRefusal::OwnDeviceNotCrossSigned => {
                "Axon's device is not cross-signed, which excluding insecure devices requires. Verify Axon or enter the recovery key, then retry. Nothing was sent."
            }
            SendTrustRefusal::VerifiedUserChangedIdentity(_) => {
                "Users you verified have a new identity. Withdraw their verification or verify them again, then retry. Nothing was sent."
            }
        };
        let mut error = Self::new(StatusCode::CONFLICT, refusal.code(), message);
        if let SendTrustRefusal::VerifiedUserChangedIdentity(users) = refusal {
            error.user_ids = Some(users);
        }
        error
    }
}

impl From<crate::uploads::StageUploadError> for ApiError {
    fn from(err: crate::uploads::StageUploadError) -> Self {
        use crate::uploads::StageUploadError;
        match err {
            StageUploadError::Invalid(msg) => ApiError::bad_request(msg),
            StageUploadError::NotFound(msg) => ApiError::not_found(msg),
            StageUploadError::Forbidden(msg) => ApiError::forbidden(msg),
            StageUploadError::TooLarge { cap } => ApiError::payload_too_large(format!(
                "upload exceeds configured limit of {cap} bytes"
            )),
            StageUploadError::Timeout(msg) => ApiError::service_unavailable(msg),
            StageUploadError::Capacity => {
                ApiError::service_unavailable("generated thumbnail staging quota reached")
            }
            StageUploadError::BudgetFull => {
                ApiError::service_unavailable("staged upload budget is full")
            }
            StageUploadError::Internal(msg) => {
                tracing::error!(error = %msg, "staged upload error serving request");
                ApiError::internal()
            }
        }
    }
}

impl From<crate::lifecycle::LoginError> for ApiError {
    fn from(err: crate::lifecycle::LoginError) -> Self {
        use crate::lifecycle::LoginError;
        match err {
            LoginError::InvalidRequest(msg) => ApiError::bad_request(msg),
            LoginError::AuthFailed(msg) => ApiError::unauthorized(msg),
            LoginError::Conflict(msg) => ApiError::conflict(msg),
            LoginError::Upstream(msg) => ApiError::bad_gateway(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            LoginError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::matrix_oauth_acquire::MatrixOAuthLoginError> for ApiError {
    fn from(err: crate::matrix_oauth_acquire::MatrixOAuthLoginError) -> Self {
        use crate::matrix_oauth_acquire::MatrixOAuthLoginError;
        match err {
            MatrixOAuthLoginError::InvalidRequest(msg) => ApiError::bad_request(msg),
            MatrixOAuthLoginError::Conflict(msg) => ApiError::conflict(msg),
            MatrixOAuthLoginError::NotFound(msg) => ApiError::not_found(msg),
            MatrixOAuthLoginError::TooMany(msg) => ApiError::too_many_requests(msg),
            MatrixOAuthLoginError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::matrix_oauth_grant::MatrixOAuthQrGrantError> for ApiError {
    fn from(err: crate::matrix_oauth_grant::MatrixOAuthQrGrantError) -> Self {
        use crate::matrix_oauth_grant::MatrixOAuthQrGrantError;
        match err {
            MatrixOAuthQrGrantError::InvalidRequest(msg) => ApiError::bad_request(msg),
            MatrixOAuthQrGrantError::Conflict(msg) => ApiError::conflict(msg),
            MatrixOAuthQrGrantError::NotFound(msg) => ApiError::not_found(msg),
            MatrixOAuthQrGrantError::TooMany(msg) => ApiError::too_many_requests(msg),
            MatrixOAuthQrGrantError::Unavailable(msg) => ApiError::service_unavailable(msg),
            MatrixOAuthQrGrantError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::lifecycle::LogoutError> for ApiError {
    fn from(err: crate::lifecycle::LogoutError) -> Self {
        use crate::lifecycle::LogoutError;
        match err {
            LogoutError::NotFound(msg) => ApiError::not_found(msg),
            LogoutError::Conflict(msg) => ApiError::conflict(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            LogoutError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::lifecycle::DeleteError> for ApiError {
    fn from(err: crate::lifecycle::DeleteError) -> Self {
        use crate::lifecycle::DeleteError;
        match err {
            DeleteError::NotFound(msg) => ApiError::not_found(msg),
            DeleteError::Conflict(msg) => ApiError::conflict(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            DeleteError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::lifecycle::RecoverError> for ApiError {
    fn from(err: crate::lifecycle::RecoverError) -> Self {
        use crate::lifecycle::RecoverError;
        match err {
            RecoverError::NotFound(msg) => ApiError::not_found(msg),
            RecoverError::Conflict(msg) => ApiError::conflict(msg),
            // A wrong/rotated key (or no Secure Backup) is a readable client error.
            RecoverError::BadRequest(msg) => ApiError::bad_request(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            RecoverError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::lifecycle::RedecryptUtdsError> for ApiError {
    fn from(err: crate::lifecycle::RedecryptUtdsError) -> Self {
        use crate::lifecycle::RedecryptUtdsError;
        match err {
            RedecryptUtdsError::NotFound(msg) => ApiError::not_found(msg),
            RedecryptUtdsError::Conflict(msg) => ApiError::conflict(msg),
            RedecryptUtdsError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::verification::VerifyError> for ApiError {
    fn from(err: crate::verification::VerifyError) -> Self {
        use crate::verification::VerifyError;
        match err {
            VerifyError::NotFound(msg) => ApiError::not_found(msg),
            // Both a logged-out account and a wrong-stage/terminal flow are conflicts
            // with the resource's current state.
            VerifyError::NotActive(msg) | VerifyError::Conflict(msg) => ApiError::conflict(msg),
            VerifyError::BadRequest(msg) => ApiError::bad_request(msg),
            VerifyError::Upstream(msg) => ApiError::bad_gateway(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            VerifyError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::trust::TrustError> for ApiError {
    fn from(err: crate::trust::TrustError) -> Self {
        use crate::trust::TrustError;
        match err {
            TrustError::NotFound(msg) => ApiError::not_found(msg),
            TrustError::NotActive(msg) => ApiError::conflict(msg),
            TrustError::Upstream(msg) => ApiError::bad_gateway(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            TrustError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::linked_events::LinkedEventError> for ApiError {
    fn from(err: crate::linked_events::LinkedEventError) -> Self {
        use crate::linked_events::LinkedEventError;
        match err {
            LinkedEventError::NotFound(msg) => ApiError::not_found(msg),
            LinkedEventError::Invalid(msg) => ApiError::bad_request(msg),
            LinkedEventError::NotActive(msg) => ApiError::conflict(msg),
            LinkedEventError::Unavailable(msg) => ApiError::service_unavailable(msg),
            LinkedEventError::Upstream(msg) => ApiError::bad_gateway(msg),
            LinkedEventError::Timeout(msg) => ApiError::gateway_timeout(msg),
            // The real cause is logged at the adapter boundary; return generic.
            LinkedEventError::Internal => ApiError::internal(),
        }
    }
}

impl From<crate::devices::DeviceListError> for ApiError {
    fn from(err: crate::devices::DeviceListError) -> Self {
        use crate::devices::DeviceListError;
        match err {
            DeviceListError::NotFound(msg) => ApiError::not_found(msg),
            DeviceListError::NotActive(msg) => ApiError::conflict(msg),
            DeviceListError::BadRequest(msg) => ApiError::bad_request(msg),
            DeviceListError::Upstream(msg) => ApiError::bad_gateway(msg),
            // The real cause is logged at the adapter/store boundary; return generic.
            DeviceListError::Internal => ApiError::internal(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axon_core::insecure_devices::SendTrustRefusal;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::{json, Value};

    use super::ApiError;
    use crate::sender::SendError;

    async fn body(refusal: SendTrustRefusal) -> (StatusCode, Value) {
        answer(SendError::TrustRefused(refusal)).await
    }

    async fn answer(error: SendError) -> (StatusCode, Value) {
        let response = ApiError::from(error).into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// The cause of an internal failure can carry SQL detail.
    #[tokio::test]
    async fn an_internal_send_error_does_not_reach_the_client() {
        let (status, body) = answer(SendError::Internal("relation \"events\"".into())).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            json!({ "error": { "code": "internal", "message": "internal server error" } })
        );
    }

    #[tokio::test]
    async fn a_room_with_no_events_is_a_409_and_not_a_missing_room() {
        let (status, body) = answer(SendError::NoEvents).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "no_events");
    }

    /// ADR 0136 decision 7: each refusal is a 409 with its stable code, and
    /// only a changed verified identity names users.
    #[tokio::test]
    async fn trust_refusals_are_409s_with_stable_codes() {
        for (refusal, code) in [
            (
                SendTrustRefusal::CrossSigningNotSetUp,
                "cross_signing_not_set_up",
            ),
            (
                SendTrustRefusal::OwnDeviceNotCrossSigned,
                "own_device_not_cross_signed",
            ),
        ] {
            let (status, body) = body(refusal).await;
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"]["code"], code);
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Nothing was sent"));
            assert!(body.get("user_ids").is_none(), "{body}");
        }

        let (status, body) = body(SendTrustRefusal::VerifiedUserChangedIdentity(vec![
            "@amy:localhost".into(),
            "@zed:localhost".into(),
        ]))
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "verified_user_changed_identity");
        assert_eq!(
            body["user_ids"],
            json!(["@amy:localhost", "@zed:localhost"])
        );
    }

    /// ADR 0143 section 6: a full staging budget and the generated-thumbnail
    /// quota are both `503 service_unavailable`, told apart by message, in
    /// the envelope every staging error already uses.
    #[tokio::test]
    async fn staging_refusals_are_503s_with_their_own_messages() {
        use crate::uploads::StageUploadError;
        for (error, message) in [
            (StageUploadError::BudgetFull, "staged upload budget is full"),
            (
                StageUploadError::Capacity,
                "generated thumbnail staging quota reached",
            ),
            (
                StageUploadError::Timeout("upload stalled: no data for 60s".into()),
                "upload stalled: no data for 60s",
            ),
        ] {
            let response = ApiError::from(error).into_response();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body,
                json!({ "error": { "code": "service_unavailable", "message": message } })
            );
        }
    }

    /// Every other error keeps the plain `{ "error": … }` envelope.
    #[tokio::test]
    async fn other_errors_keep_the_plain_envelope() {
        let response = ApiError::conflict("busy").into_response();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            json!({"error": {"code": "conflict", "message": "busy"}})
        );
    }
}
