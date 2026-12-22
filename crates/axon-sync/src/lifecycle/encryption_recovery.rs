//! First-time encryption recovery and explicitly authorized identity reset (ADR 0152).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axon_core::encryption_recovery::{
    EncryptionRecoveryCommand as Command, EncryptionRecoveryError as Error,
    EncryptionRecoveryResult as Outcome,
};
use matrix_sdk::encryption::{
    recovery::{IdentityResetHandle, RecoveryError},
    CrossSigningResetAuthType, CrossSigningResetHandle,
};
use matrix_sdk::ruma::{
    api::{
        client::{
            backup::{get_latest_backup_info, BackupAlgorithm},
            keys::get_keys,
            uiaa::{AuthData, AuthType, MatrixUserIdentifier, UserIdentifier},
        },
        error::ErrorKind,
    },
    encryption::KeyUsage,
    events::secret_storage::default_key::SecretStorageDefaultKeyEventContent,
};
use matrix_sdk::Client;
use matrix_sdk_base::crypto::store::CryptoStore;
use tokio::time::{timeout, Instant};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use super::{derive_verified, AccountLifecycle, LifecycleError};
use crate::manager::{ClientGeneration, ClientRequest};
use crate::matrix_oauth_device_grant::{is_loopback, validate_verification_uri};
use crate::own_identity;

const FLOW_LIFETIME: Duration = Duration::from_secs(300);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(90);
// SDK reset can poll for approval for two minutes before committing the keys
// and cleaning up the old backup. Reserve a full recovery budget after polling.
const SDK_AUTH_TIMEOUT: Duration = Duration::from_secs(120 + 90);

#[derive(Clone, Default)]
pub(super) struct RecoveryFlows(Arc<Mutex<HashMap<Uuid, Flow>>>);

struct Flow {
    id: Uuid,
    session_id: Uuid,
    generation: ClientGeneration,
    expires: Instant,
    cancel_expiry: Option<DropGuard>,
    master_key: Option<String>,
    step: Step,
}

enum Step {
    ConfirmReset,
    Setup(CrossSigningResetHandle),
    Reset(IdentityResetHandle),
}

impl Step {
    fn auth_type(&self) -> Option<&CrossSigningResetAuthType> {
        match self {
            Self::ConfirmReset => None,
            Self::Setup(handle) => Some(handle.auth_type()),
            Self::Reset(handle) => Some(handle.auth_type()),
        }
    }
}

impl RecoveryFlows {
    fn entries(&self) -> MutexGuard<'_, HashMap<Uuid, Flow>> {
        self.0.lock().expect("encryption recovery flows poisoned")
    }

    pub(super) fn clear(&self, account_id: Uuid) {
        self.entries().remove(&account_id);
    }

    fn clear_matching(&self, account_id: Uuid, id: Uuid, expires: Instant) {
        let mut entries = self.entries();
        if entries
            .get(&account_id)
            .is_some_and(|flow| flow.id == id && flow.expires == expires)
        {
            entries.remove(&account_id);
        }
    }

    fn reject_pending(&self, account_id: Uuid, generation: ClientGeneration) -> Result<(), Error> {
        let mut entries = self.entries();
        if let Some(flow) = entries.get(&account_id) {
            if flow.generation == generation && Instant::now() < flow.expires {
                return Err(Error::FlowInProgress);
            }
            entries.remove(&account_id);
        }
        Ok(())
    }

    fn take(
        &self,
        account_id: Uuid,
        session_id: Uuid,
        generation: ClientGeneration,
        command: &Command,
    ) -> Result<Flow, Error> {
        let (id, confirmation, cancel) = match command {
            Command::ConfirmReset(id) => (*id, true, false),
            Command::Authenticate { flow_id, .. } => (*flow_id, false, false),
            Command::Cancel(id) => (*id, false, true),
            _ => return Err(Error::WrongStep),
        };
        let mut entries = self.entries();
        let Some(flow) = entries.get(&account_id) else {
            return Err(Error::FlowNotFound);
        };
        if flow.generation != generation || Instant::now() >= flow.expires {
            entries.remove(&account_id);
            return Err(Error::FlowNotFound);
        }
        if flow.id != id || flow.session_id != session_id {
            return Err(Error::FlowNotFound);
        }
        if !cancel && confirmation != matches!(flow.step, Step::ConfirmReset) {
            return Err(Error::WrongStep);
        }
        if let Command::Authenticate { password, .. } = command {
            let password_expected = matches!(
                flow.step.auth_type(),
                Some(CrossSigningResetAuthType::Uiaa(_))
            );
            if password_expected != password.is_some() {
                return Err(Error::WrongStep);
            }
        }
        let mut flow = entries.remove(&account_id).ok_or(Error::FlowNotFound)?;
        drop(flow.cancel_expiry.take());
        Ok(flow)
    }
}

impl AccountLifecycle {
    /// Submit one bounded recovery step. The task owns the request after submission
    /// so dropping its HTTP response future cannot interrupt an upstream write.
    pub async fn change_encryption_recovery(
        &self,
        account_id: Uuid,
        session_id: Uuid,
        command: Command,
    ) -> Result<Outcome, Error> {
        let action = match &command {
            Command::Setup => "setup",
            Command::PrepareReset => "prepare_reset",
            Command::ConfirmReset(_) => "confirm_reset",
            Command::Authenticate { .. } => "authenticate",
            Command::Cancel(_) => "cancel",
        };
        let lifecycle = self.clone();
        self.tracker
            .spawn(async move {
                let (_, client, _identity) = timeout(
                    ACQUIRE_TIMEOUT,
                    lifecycle.lock_active_account_client(account_id),
                )
                .await
                .map_err(|_| Error::AccountBusy)?
                .map_err(|error| match error {
                    LifecycleError::NotFound(_) => Error::AccountNotFound,
                    LifecycleError::NotActive(_) | LifecycleError::BeingDeleted(_) => Error::AccountInactive,
                    _ => Error::Upstream,
                })?;
                let result = lifecycle.recovery_step(account_id, session_id, &client, command).await;
                // Neither the SDK error nor the result's success payload is safe to log.
                tracing::info!(%account_id, action, outcome = ?result.as_ref().err(), "account encryption recovery step settled");
                result
            })
            .await
            .map_err(|_| Error::Internal)?
    }

    async fn recovery_step(
        &self,
        account_id: Uuid,
        session_id: Uuid,
        client: &ClientRequest<Client>,
        command: Command,
    ) -> Result<Outcome, Error> {
        let generation = client.generation();
        match command {
            Command::Setup | Command::PrepareReset => {
                self.encryption_recovery
                    .reject_pending(account_id, generation)?;
                let master_key = bounded(PREFLIGHT_TIMEOUT, master_key(client)).await?;
                let mut flow = Flow {
                    id: Uuid::new_v4(),
                    session_id,
                    generation,
                    expires: Instant::now() + FLOW_LIFETIME,
                    cancel_expiry: None,
                    master_key: master_key.clone(),
                    step: Step::ConfirmReset,
                };
                if matches!(command, Command::PrepareReset) {
                    if master_key.is_none() {
                        return Err(Error::UnavailableIdentity);
                    }
                } else {
                    if master_key.is_some() {
                        return self
                            .finish_encryption_recovery(account_id, client, None)
                            .await;
                    }
                    bounded(PREFLIGHT_TIMEOUT, require_first_identity_setup(client)).await?;
                    // We established there is no old identity to replace. This SDK
                    // entry point holds the uncommitted signing keys across UIAA.
                    let Some(handle) = bounded(RECOVERY_TIMEOUT, async {
                        client
                            .encryption()
                            .reset_cross_signing()
                            .await
                            .map_err(sdk_error)
                    })
                    .await?
                    else {
                        return self
                            .finish_encryption_recovery(account_id, client, None)
                            .await;
                    };
                    flow.step = Step::Setup(handle);
                }
                self.wait_for_recovery_input(account_id, client, flow)
            }
            continuation => {
                let mut flow = self.encryption_recovery.take(
                    account_id,
                    session_id,
                    generation,
                    &continuation,
                )?;
                if matches!(continuation, Command::Cancel(_)) {
                    return Ok(Outcome::Cancelled);
                }
                bounded(PREFLIGHT_TIMEOUT, async {
                    if master_key(client).await? != flow.master_key {
                        return Err(Error::IdentityChanged);
                    }
                    if matches!(flow.step, Step::Setup(_)) {
                        require_first_identity_setup(client).await?;
                    }
                    Ok(())
                })
                .await?;
                if let Command::Authenticate { password, .. } = continuation {
                    let auth = auth_data(client, &flow.step, password)?;
                    let replacing = matches!(flow.step, Step::Reset(_));
                    bounded(SDK_AUTH_TIMEOUT, async {
                        match flow.step {
                            Step::Setup(handle) => {
                                if !handle.auth(auth).await.map_err(sdk_error)? {
                                    return Err(Error::AuthenticationFailed);
                                }
                                Ok(())
                            }
                            Step::Reset(handle) => handle.reset(auth).await.map_err(recovery_error),
                            Step::ConfirmReset => Err(Error::WrongStep),
                        }
                    })
                    .await?;
                    let replaced_key = flow.master_key.as_deref().filter(|_| replacing);
                    return self
                        .finish_encryption_recovery(account_id, client, replaced_key)
                        .await;
                }
                let Some(handle) = bounded(RECOVERY_TIMEOUT, async {
                    client
                        .encryption()
                        .recovery()
                        .reset_identity()
                        .await
                        .map_err(recovery_error)
                })
                .await?
                else {
                    return self
                        .finish_encryption_recovery(account_id, client, flow.master_key.as_deref())
                        .await;
                };
                flow.step = Step::Reset(handle);
                self.wait_for_recovery_input(account_id, client, flow)
            }
        }
    }

    async fn finish_encryption_recovery(
        &self,
        account_id: Uuid,
        client: &ClientRequest<Client>,
        replaced_key: Option<&str>,
    ) -> Result<Outcome, Error> {
        bounded(RECOVERY_TIMEOUT, async {
            require_recovery_identity(client, replaced_key).await?;
            let observation = own_identity::observe(client, account_id).await;
            if !observation.verified {
                return Err(Error::UnavailableIdentity);
            }
            // Persist before publishing a new recovery key. A store failure
            // still allows setup to resume with this signing identity.
            own_identity::persist(&self.store, account_id, &observation, &self.live_tx)
                .await
                .map_err(|_| Error::Internal)?;
            require_current_backup(client).await?;
            let recovery_key = client
                .encryption()
                .recovery()
                .enable()
                .await
                .map_err(recovery_error)?;
            Ok(Outcome::Complete { recovery_key })
        })
        .await
    }

    fn wait_for_recovery_input(
        &self,
        account_id: Uuid,
        client: &Client,
        mut flow: Flow,
    ) -> Result<Outcome, Error> {
        let flow_id = flow.id;
        let outcome = match flow.step.auth_type() {
            None => Outcome::ConfirmReset { flow_id },
            Some(CrossSigningResetAuthType::Uiaa(info))
                if info.auth_info().flows.iter().any(|flow| {
                    flow.stages
                        .iter()
                        .filter(|stage| !info.auth_info().completed.contains(stage))
                        .eq([&AuthType::Password])
                }) =>
            {
                Outcome::Password { flow_id }
            }
            Some(CrossSigningResetAuthType::OAuth(info)) => {
                let homeserver = client.homeserver();
                let allow_loopback_http = homeserver.scheme() == "http" && is_loopback(&homeserver);
                let approval_url =
                    validate_verification_uri(info.approval_url.as_str(), allow_loopback_http)
                        .ok_or(Error::UnsupportedAuthentication)?;
                Outcome::OAuth {
                    flow_id,
                    approval_url: approval_url.into(),
                }
            }
            _ => return Err(Error::UnsupportedAuthentication),
        };
        flow.expires = Instant::now() + FLOW_LIFETIME;
        let expires = flow.expires;
        let expiry = CancellationToken::new();
        flow.cancel_expiry = Some(expiry.clone().drop_guard());
        self.encryption_recovery.entries().insert(account_id, flow);
        let flows = self.encryption_recovery.clone();
        let cancel = self.cancel.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => (),
                _ = expiry.cancelled() => return,
                _ = tokio::time::sleep_until(expires) => (),
            }
            flows.clear_matching(account_id, flow_id, expires);
        });
        Ok(outcome)
    }
}

fn auth_data(client: &Client, step: &Step, password: Option<String>) -> Result<AuthData, Error> {
    match (step.auth_type(), password) {
        (Some(CrossSigningResetAuthType::Uiaa(info)), Some(password)) => {
            let user_id = client.user_id().ok_or(Error::Internal)?;
            Ok(info.as_password_auth_data(
                UserIdentifier::Matrix(MatrixUserIdentifier::new(user_id.to_string())),
                password,
            ))
        }
        (Some(CrossSigningResetAuthType::OAuth(info)), None) => Ok(info.as_auth_data()),
        _ => Err(Error::WrongStep),
    }
}

async fn master_key(client: &Client) -> Result<Option<String>, Error> {
    let user_id = client.user_id().ok_or(Error::Internal)?;
    let mut query = get_keys::v3::Request::new();
    query.device_keys.insert(user_id.to_owned(), Vec::new());
    let response = client.send(query).await.map_err(|_| Error::Upstream)?;
    if !response.failures.is_empty() {
        return Err(Error::Upstream);
    }
    let Some(key) = response.master_keys.get(user_id) else {
        return if response.self_signing_keys.contains_key(user_id)
            || response.user_signing_keys.contains_key(user_id)
        {
            Err(Error::UnavailableIdentity)
        } else {
            Ok(None)
        };
    };
    let key = key.deserialize().map_err(|_| Error::UnavailableIdentity)?;
    if key.user_id != user_id || key.usage != [KeyUsage::Master] || key.keys.len() != 1 {
        return Err(Error::UnavailableIdentity);
    }
    Ok(key.keys.into_values().next())
}

async fn require_no_secret_storage(client: &Client) -> Result<(), Error> {
    let key = client
        .account()
        .fetch_account_data_static::<SecretStorageDefaultKeyEventContent>()
        .await
        .map_err(sdk_error)?;
    if let Some(key) = key {
        // SDK reset publishes an empty object to disable Secret Storage.
        let content: serde_json::Value =
            serde_json::from_str(key.json().get()).map_err(|_| Error::Upstream)?;
        if !content.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(Error::SecretStorageExists);
        }
    }
    Ok(())
}

async fn local_own_identity(
    client: &Client,
) -> Result<Option<matrix_sdk::encryption::identities::UserIdentity>, Error> {
    let user_id = client.user_id().ok_or(Error::Internal)?;
    client
        .encryption()
        .get_user_identity(user_id)
        .await
        .map_err(|_| Error::Internal)
}

async fn require_first_identity_setup(client: &Client) -> Result<(), Error> {
    require_no_secret_storage(client).await?;
    if local_own_identity(client).await?.is_some() {
        return Err(Error::UnavailableIdentity);
    }
    if client
        .encryption()
        .backups()
        .fetch_exists_on_server()
        .await
        .map_err(sdk_error)?
    {
        return Err(Error::BackupUnavailable);
    }
    Ok(())
}

async fn bounded<T>(
    duration: Duration,
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    timeout(duration, operation)
        .await
        .map_err(|_| Error::Upstream)?
}

async fn require_recovery_identity(
    client: &Client,
    replaced_key: Option<&str>,
) -> Result<(), Error> {
    let remote_key = master_key(client)
        .await?
        .ok_or(Error::UnavailableIdentity)?;
    if replaced_key == Some(remote_key.as_str()) {
        return Err(Error::ResetIncomplete);
    }
    require_no_secret_storage(client).await?;
    let encryption = client.encryption();
    if !derive_verified(client).await {
        // Signature upload has already completed. Apply a fresh keys query to
        // the crypto store if the SDK's best-effort query did not update it.
        let user_id = client.user_id().ok_or(Error::Internal)?;
        encryption
            .request_user_identity(user_id)
            .await
            .map_err(|_| Error::Upstream)?;
    }
    let local_key = local_own_identity(client)
        .await?
        .filter(|identity| identity.is_verified())
        .and_then(|identity| {
            identity
                .master_key()
                .get_first_key()
                .map(|key| key.to_base64())
        });
    if local_key.as_deref() != Some(remote_key.as_str())
        || !encryption
            .cross_signing_status()
            .await
            .is_some_and(|status| status.is_complete())
        || !derive_verified(client).await
    {
        return Err(Error::UnavailableIdentity);
    }
    Ok(())
}

async fn require_current_backup(client: &ClientRequest<Client>) -> Result<(), Error> {
    let enabled = client.encryption().backups().are_enabled().await;
    let backup = match client
        .send(get_latest_backup_info::v3::Request::new())
        .await
    {
        Ok(backup) if enabled => backup,
        Ok(_) => return Err(Error::BackupUnavailable),
        Err(err) if err.client_api_error_kind() == Some(&ErrorKind::NotFound) => {
            return if enabled {
                Err(Error::BackupUnavailable)
            } else {
                Ok(())
            };
        }
        Err(_) => return Err(Error::Upstream),
    };
    let store = client
        .account_client()
        .recovery_store()
        .ok_or(Error::Internal)?;
    let local = store
        .load_backup_keys()
        .await
        .map_err(|_| Error::Internal)?;
    let algorithm = backup
        .algorithm
        .deserialize()
        .map_err(|_| Error::BackupUnavailable)?;
    let BackupAlgorithm::MegolmBackupV1Curve25519AesSha2(auth) = algorithm else {
        return Err(Error::BackupUnavailable);
    };
    if local.backup_version.as_deref() != Some(backup.version.as_str())
        || local
            .decryption_key
            .is_none_or(|key| key.megolm_v1_public_key().to_base64() != auth.public_key.encode())
    {
        return Err(Error::BackupUnavailable);
    }
    Ok(())
}

fn recovery_error(error: RecoveryError) -> Error {
    match error {
        RecoveryError::Sdk(error) => sdk_error(error),
        RecoveryError::BackupExistsOnServer => Error::BackupUnavailable,
        _ => Error::Upstream,
    }
}

fn sdk_error(error: matrix_sdk::Error) -> Error {
    if error.as_uiaa_response().is_some() {
        return Error::AuthenticationFailed;
    }
    Error::Upstream
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::{http::StatusCode, routing::post, Json, Router};
    use matrix_sdk::{
        authentication::matrix::MatrixSession, ruma::api::MatrixVersion, SessionMeta, SessionTokens,
    };
    use serde_json::json;

    #[tokio::test]
    async fn auth_mismatch_leaves_challenge_available_for_its_owner_to_cancel() {
        for oauth in [false, true] {
            let challenge = if oauth {
                json!({
                    "session": "fixture",
                    "flows": [{"stages": ["m.oauth"]}],
                    "params": {"m.oauth": {"url": "https://auth.example.org/approve"}}
                })
            } else {
                json!({"session": "fixture", "flows": [{"stages": ["m.login.password"]}]})
            };
            let app = Router::new().route(
                "/_matrix/client/v3/keys/device_signing/upload",
                post(move || async move { (StatusCode::UNAUTHORIZED, Json(challenge)) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = Client::builder()
                .homeserver_url(url)
                .server_versions([MatrixVersion::V1_11])
                .build()
                .await
                .unwrap();
            client
                .matrix_auth()
                .restore_session(
                    MatrixSession {
                        meta: SessionMeta {
                            user_id: matrix_sdk::ruma::user_id!("@alice:localhost").to_owned(),
                            device_id: "AXON".into(),
                        },
                        tokens: SessionTokens {
                            access_token: "fixture".into(),
                            refresh_token: None,
                        },
                    },
                    Default::default(),
                )
                .await
                .unwrap();
            let handle = client
                .encryption()
                .reset_cross_signing()
                .await
                .unwrap()
                .unwrap();

            let flows = RecoveryFlows::default();
            let account_id = Uuid::new_v4();
            let session_id = Uuid::new_v4();
            let generation = ClientGeneration(1);
            let id = Uuid::new_v4();
            flows.entries().insert(
                account_id,
                Flow {
                    id,
                    session_id,
                    generation,
                    expires: Instant::now() + FLOW_LIFETIME,
                    cancel_expiry: None,
                    master_key: None,
                    step: Step::Setup(handle),
                },
            );
            let mismatch = Command::Authenticate {
                flow_id: id,
                password: oauth.then(|| "fixture".to_owned()),
            };
            assert!(matches!(
                flows.take(account_id, session_id, generation, &mismatch),
                Err(Error::WrongStep)
            ));
            let cancel = Command::Cancel(id);
            assert!(matches!(
                flows.take(account_id, Uuid::new_v4(), generation, &cancel),
                Err(Error::FlowNotFound)
            ));
            assert!(flows
                .take(account_id, session_id, generation, &cancel)
                .is_ok());
            assert!(matches!(
                flows.take(account_id, session_id, generation, &cancel),
                Err(Error::FlowNotFound)
            ));
            server.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn confirmation_is_session_bound_single_use_and_invalid_after_replacement() {
        let flows = RecoveryFlows::default();
        let account_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let generation = ClientGeneration(1);
        let make_flow = || Flow {
            id: Uuid::new_v4(),
            session_id,
            generation,
            expires: Instant::now() + FLOW_LIFETIME,
            cancel_expiry: None,
            master_key: Some("fixture".to_owned()),
            step: Step::ConfirmReset,
        };
        let flow = make_flow();
        let id = flow.id;
        flows.entries().insert(account_id, flow);
        assert!(matches!(
            flows.reject_pending(account_id, generation),
            Err(Error::FlowInProgress)
        ));
        let confirm = Command::ConfirmReset(id);
        assert!(matches!(
            flows.take(account_id, Uuid::new_v4(), generation, &confirm),
            Err(Error::FlowNotFound)
        ));
        assert!(matches!(
            flows.take(
                account_id,
                session_id,
                generation,
                &Command::Authenticate {
                    flow_id: id,
                    password: None,
                }
            ),
            Err(Error::WrongStep)
        ));
        assert!(flows
            .take(account_id, session_id, generation, &confirm)
            .is_ok());
        assert!(matches!(
            flows.take(account_id, session_id, generation, &confirm),
            Err(Error::FlowNotFound)
        ));

        let flow = make_flow();
        let id = flow.id;
        flows.entries().insert(account_id, flow);
        assert!(matches!(
            flows.take(
                account_id,
                session_id,
                ClientGeneration(2),
                &Command::ConfirmReset(id)
            ),
            Err(Error::FlowNotFound)
        ));

        let flow = make_flow();
        let id = flow.id;
        flows.entries().insert(account_id, flow);
        tokio::time::advance(FLOW_LIFETIME).await;
        assert!(matches!(
            flows.take(
                account_id,
                session_id,
                generation,
                &Command::ConfirmReset(id)
            ),
            Err(Error::FlowNotFound)
        ));
    }
}
