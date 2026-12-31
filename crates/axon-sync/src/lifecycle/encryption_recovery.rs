//! First-time encryption recovery and explicitly authorized identity reset (ADR 0152).

use std::future::Future;
use std::time::Duration;

use axon_core::encryption_recovery::{
    EncryptionRecoveryCommand as Command, EncryptionRecoveryError as Error,
    EncryptionRecoveryResult as Outcome,
};
use matrix_sdk::ruma::{
    api::{
        client::{
            backup::{get_latest_backup_info, BackupAlgorithm},
            config::get_global_account_data,
            keys::get_keys,
            uiaa::{AuthData, AuthType, MatrixUserIdentifier, UserIdentifier},
        },
        error::ErrorKind,
    },
    encryption::KeyUsage,
    events::{
        secret_storage::default_key::SecretStorageDefaultKeyEventContent, StaticEventContent,
    },
};
use matrix_sdk::{
    config::RequestConfig,
    encryption::{
        recovery::{IdentityResetHandle, RecoveryError},
        CrossSigningResetAuthType, CrossSigningResetHandle,
    },
    Client,
};
use matrix_sdk_base::crypto::{secret_storage::SecretStorageKey, store::CryptoStore};
use tokio::sync::OwnedMutexGuard;
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::Instrument;
use uuid::Uuid;

use super::{derive_verified, AccountLifecycle, LifecycleError};
use crate::backup_coverage;
use crate::manager::ClientRequest;
use crate::matrix_oauth_device_grant::{is_loopback, validate_verification_uri};
use crate::own_identity;

const FLOW_LIFETIME: Duration = Duration::from_secs(300);
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(15);
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(30);
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(90);
const SECRET_STORAGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
// SDK reset can poll for approval for two minutes before committing the keys
// and cleaning up the old backup. Reserve a full recovery budget after polling.
const SDK_AUTH_TIMEOUT: Duration = Duration::from_secs(120 + 90);

pub(crate) struct RecoveryFlow {
    id: Uuid,
    session_id: Uuid,
    expires: Instant,
    cancel_expiry: Option<DropGuard>,
    master_key: Option<String>,
    /// The coverage report this reset relies on, checked before each step that
    /// can delete the backups.
    backup_revision: Option<String>,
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

    fn awaits_browser_approval(&self) -> bool {
        matches!(self.auth_type(), Some(CrossSigningResetAuthType::OAuth(_)))
    }
}

fn reject_pending(pending: &mut Option<RecoveryFlow>) -> Result<(), Error> {
    if let Some(flow) = pending.as_ref() {
        let remaining = flow.expires.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            return Err(Error::FlowInProgress {
                retry_after: remaining.as_secs() as u32 + u32::from(remaining.subsec_nanos() > 0),
            });
        }
    }
    *pending = None;
    Ok(())
}

fn take_pending(
    pending: &mut Option<RecoveryFlow>,
    session_id: Uuid,
    command: &Command,
) -> Result<RecoveryFlow, Error> {
    let (id, confirmation, cancel) = match command {
        Command::ConfirmReset(id) => (*id, true, false),
        Command::Authenticate { flow_id, .. } => (*flow_id, false, false),
        Command::Cancel(id) => (*id, false, true),
        _ => return Err(Error::WrongStep),
    };
    let flow = pending.as_ref().ok_or(Error::FlowNotFound)?;
    if Instant::now() >= flow.expires {
        *pending = None;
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
    let mut flow = pending.take().ok_or(Error::FlowNotFound)?;
    drop(flow.cancel_expiry.take());
    Ok(flow)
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
            Command::PrepareReset { .. } => "prepare_reset",
            Command::ConfirmReset(_) => "confirm_reset",
            Command::Authenticate { .. } => "authenticate",
            Command::Cancel(_) => "cancel",
        };
        let lifecycle = self.clone();
        self.tracker
            .spawn(async move {
                let result = async {
                    let (client, _identity) = lifecycle.acquire_for_recovery(account_id).await?;
                    lifecycle.recovery_step(account_id, session_id, &client, command).await
                }.await;
                // Neither the SDK error nor the result's success payload is safe to log.
                tracing::info!(outcome = ?result.as_ref().err(), "account encryption recovery step settled");
                result
            }.instrument(tracing::info_span!("encryption_recovery", %account_id, action)))
            .await
            .map_err(|_| Error::Internal)?
    }

    pub(super) async fn acquire_for_recovery(
        &self,
        account_id: Uuid,
    ) -> Result<(ClientRequest<Client>, OwnedMutexGuard<()>), Error> {
        let result = timeout(ACQUIRE_TIMEOUT, self.lock_active_account_client(account_id))
            .await
            .map_err(|_| Error::AccountBusy)
            .and_then(|result| {
                result.map_err(|error| match error {
                    LifecycleError::NotFound(_) => Error::AccountNotFound,
                    LifecycleError::NotActive(_) | LifecycleError::BeingDeleted(_) => {
                        Error::AccountInactive
                    }
                    LifecycleError::Store(_) => Error::Internal,
                    _ => Error::Upstream,
                })
            });
        let (_, client, identity) = log_stage("acquire_account", result)?;
        Ok((client, identity))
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
            command @ (Command::Setup | Command::PrepareReset { .. }) => {
                self.manager
                    .with_pending_recovery(account_id, generation, reject_pending)
                    .await
                    .ok_or(Error::AccountBusy)??;
                let master_key =
                    bounded("read_master_key", PREFLIGHT_TIMEOUT, master_key(client)).await?;
                let (reset, backup_revision) = match command {
                    Command::PrepareReset { backup_revision } => (true, backup_revision),
                    _ => (false, None),
                };
                let mut flow = RecoveryFlow {
                    id: Uuid::new_v4(),
                    session_id,
                    expires: Instant::now() + FLOW_LIFETIME,
                    cancel_expiry: None,
                    master_key: master_key.clone(),
                    backup_revision,
                    step: Step::ConfirmReset,
                };
                if reset {
                    if master_key.is_none() {
                        return Err(Error::UnavailableIdentity);
                    }
                    require_backup_revision(client, &flow).await?;
                } else {
                    if master_key.is_some() {
                        return self
                            .finish_encryption_recovery(account_id, client, None)
                            .await;
                    }
                    bounded(
                        "check_first_setup",
                        PREFLIGHT_TIMEOUT,
                        require_first_identity_setup(client),
                    )
                    .await?;
                    // We established there is no old identity to replace. This SDK
                    // entry point holds the uncommitted signing keys across UIAA.
                    let Some(handle) = bounded("start_signing", RECOVERY_TIMEOUT, async {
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
                self.wait_for_recovery_input(account_id, client, flow).await
            }
            continuation => {
                let mut flow = self
                    .manager
                    .with_pending_recovery(account_id, generation, |pending| {
                        take_pending(pending, session_id, &continuation)
                    })
                    .await
                    .ok_or(Error::FlowNotFound)??;
                if matches!(continuation, Command::Cancel(_)) {
                    return Ok(Outcome::Cancelled);
                }
                bounded("recheck_identity", PREFLIGHT_TIMEOUT, async {
                    if master_key(client).await? != flow.master_key {
                        return Err(Error::IdentityChanged);
                    }
                    if matches!(flow.step, Step::Setup(_)) {
                        require_first_identity_setup(client).await?;
                    }
                    Ok(())
                })
                .await?;
                // Last, so as little as possible can change before the SDK
                // deletes the backups. There is no later check: once the SDK
                // has authorization it replaces the identity first, and
                // stopping between the two would leave half a reset.
                require_backup_revision(client, &flow).await?;
                if let Command::Authenticate { password, .. } = continuation {
                    let auth = auth_data(client, &flow.step, password)?;
                    let replacing = matches!(flow.step, Step::Reset(_));
                    let browser = flow.step.awaits_browser_approval();
                    let authorized = bounded("authorize_signing", SDK_AUTH_TIMEOUT, async {
                        match flow.step {
                            Step::Setup(handle) => match handle.auth(auth).await {
                                Ok(true) => Ok(()),
                                Ok(false) => Err(Error::AuthenticationFailed),
                                Err(error) => Err(authorization_error(error, browser)),
                            },
                            Step::Reset(handle) => {
                                handle.reset(auth).await.map_err(|error| match error {
                                    RecoveryError::Sdk(error) => {
                                        authorization_error(error, browser)
                                    }
                                    error => recovery_error(error),
                                })
                            }
                            Step::ConfirmReset => Err(Error::WrongStep),
                        }
                    })
                    .await;
                    settle_authorization(client, authorized, flow.master_key.as_deref()).await?;
                    let replaced_key = flow.master_key.as_deref().filter(|_| replacing);
                    return self
                        .finish_encryption_recovery(account_id, client, replaced_key)
                        .await;
                }
                let Some(handle) = bounded("start_reset", RECOVERY_TIMEOUT, async {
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
                self.wait_for_recovery_input(account_id, client, flow).await
            }
        }
    }

    async fn finish_encryption_recovery(
        &self,
        account_id: Uuid,
        client: &ClientRequest<Client>,
        replaced_key: Option<&str>,
    ) -> Result<Outcome, Error> {
        bounded("prepare_recovery", RECOVERY_TIMEOUT, async {
            log_stage(
                "check_identity",
                require_recovery_identity(client, replaced_key).await,
            )?;
            let observation = own_identity::observe(client, account_id).await;
            if !observation.verified {
                return log_stage("observe_identity", Err(Error::UnavailableIdentity));
            }
            log_stage(
                "persist_identity",
                own_identity::persist(&self.store, account_id, &observation, &self.live_tx)
                    .await
                    .map_err(|_| Error::Internal),
            )?;
            log_stage("check_backup", require_current_backup(client).await)?;
            if !client.encryption().backups().are_enabled().await {
                log_stage(
                    "enable_backup",
                    client
                        .encryption()
                        .recovery()
                        .enable_backup()
                        .await
                        .map_err(recovery_error),
                )?;
            }
            Ok(())
        })
        .await?;
        let recovery_key = publish_secret_storage(client).await?;
        Ok(Outcome::Complete { recovery_key })
    }

    async fn wait_for_recovery_input(
        &self,
        account_id: Uuid,
        client: &ClientRequest<Client>,
        mut flow: RecoveryFlow,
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
        let generation = client.generation();
        self.manager
            .with_pending_recovery(account_id, generation, |pending| {
                *pending = Some(flow);
            })
            .await
            .ok_or(Error::AccountBusy)?;
        let manager = self.manager.clone();
        let cancel = self.cancel.clone();
        self.tracker.spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => (),
                _ = expiry.cancelled() => return,
                _ = tokio::time::sleep_until(expires) => (),
            }
            manager
                .with_pending_recovery(account_id, generation, |pending| {
                    if pending
                        .as_ref()
                        .is_some_and(|flow| flow.id == flow_id && flow.expires == expires)
                    {
                        *pending = None;
                    }
                })
                .await;
        });
        Ok(outcome)
    }
}

/// Refuse to go on if the reset is tied to a coverage report and the backups
/// have changed since.
async fn require_backup_revision(client: &Client, flow: &RecoveryFlow) -> Result<(), Error> {
    let Some(expected) = &flow.backup_revision else {
        return Ok(());
    };
    let check = backup_coverage::check_revision(client, expected);
    let result = timeout(PREFLIGHT_TIMEOUT, check)
        .await
        .unwrap_or(Err(Error::BackupCheckFailed));
    log_stage("check_backup_revision", result)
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

/// Lets a missing approval stand only if the identity is still the one the flow
/// started from. The SDK's deadline can cut off an upload that the homeserver
/// then accepts, so a changed or unreadable identity leaves the outcome unknown.
async fn settle_authorization(
    client: &Client,
    authorized: Result<(), Error>,
    before: Option<&str>,
) -> Result<(), Error> {
    if matches!(authorized, Err(Error::ApprovalNotReceived)) {
        bounded("confirm_unchanged", PREFLIGHT_TIMEOUT, async {
            match master_key(client).await {
                Ok(current) if current.as_deref() == before => Ok(()),
                _ => Err(Error::Upstream),
            }
        })
        .await?;
    }
    authorized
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

fn log_stage<T>(stage: &'static str, result: Result<T, Error>) -> Result<T, Error> {
    match &result {
        Err(category @ (Error::Upstream | Error::Internal)) => {
            tracing::warn!(stage, ?category, "encryption recovery stage failed");
        }
        Err(category) => tracing::debug!(stage, ?category, "encryption recovery stage refused"),
        Ok(_) => {}
    }
    result
}

async fn bounded<T>(
    stage: &'static str,
    duration: Duration,
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match timeout(duration, operation).await {
        Ok(result) => log_stage(stage, result),
        Err(_) => {
            tracing::warn!(stage, "encryption recovery deadline elapsed");
            Err(Error::Upstream)
        }
    }
}

async fn publish_secret_storage(client: &Client) -> Result<String, Error> {
    let key = SecretStorageKey::new();
    let storage = client.encryption().secret_storage();
    // Preparing the store writes secrets but leaves the default key alone.
    let store = bounded("prepare_secret_storage", PREFLIGHT_TIMEOUT, async {
        storage
            .create_secret_store()
            .with_key(&key)
            .prepare()
            .await
            .map_err(|_| Error::Upstream)
    })
    .await?;

    let request_config = RequestConfig::new()
        .disable_retry()
        .timeout(SECRET_STORAGE_REQUEST_TIMEOUT);
    // Give the HTTP request its own deadline inside the detached task. The
    // outer deadline also covers SDK work such as waiting for token refresh.
    match bounded("publish_default_key", PREFLIGHT_TIMEOUT, async {
        store
            .publish(Some(request_config))
            .await
            .map_err(|_| Error::Upstream)
    })
    .await
    {
        Ok(store) => Ok(store.secret_storage_key()),
        Err(_) => {
            // A failed response can follow a committed PUT. Keep the key
            // available while we confirm the homeserver's selection.
            let confirmed = bounded(
                "read_default_key",
                PREFLIGHT_TIMEOUT,
                confirm_default_key(client, key.key_id(), request_config),
            )
            .await?;
            if confirmed {
                Ok(key.to_base58())
            } else {
                log_stage("publish_secret_storage", Err(Error::Upstream))
            }
        }
    }
}

async fn confirm_default_key(
    client: &Client,
    key_id: &str,
    request_config: RequestConfig,
) -> Result<bool, Error> {
    let user_id = client.user_id().ok_or(Error::Internal)?;
    let request = get_global_account_data::v3::Request::new(
        user_id.to_owned(),
        SecretStorageDefaultKeyEventContent::TYPE.into(),
    );

    for delay_ms in [0, 250, 500, 1000] {
        if delay_ms != 0 {
            sleep(Duration::from_millis(delay_ms)).await;
        }
        // An absent or empty event may be visible while the server finishes the PUT.
        let response = client
            .send(request.clone())
            .with_request_config(request_config)
            .await;
        let event = response.ok().and_then(|response| {
            response
                .account_data
                .deserialize_as_unchecked::<SecretStorageDefaultKeyEventContent>()
                .ok()
        });
        if let Some(event) = event {
            // A different default key may have been selected by another client.
            return Ok(event.key_id == key_id);
        }
    }
    Err(Error::Upstream)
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

/// The SDK repeats a refused upload for two minutes while it waits for a browser
/// approval, then reports a timeout. A missing approval is the usual cause, but
/// the client also retries throttling and server errors within that time. A
/// password has no approval to wait for, so its timeout says nothing about one.
fn authorization_error(error: matrix_sdk::Error, browser: bool) -> Error {
    match error {
        matrix_sdk::Error::Timeout if browser => Error::ApprovalNotReceived,
        error => sdk_error(error),
    }
}

fn sdk_error(error: matrix_sdk::Error) -> Error {
    match error {
        matrix_sdk::Error::CryptoStoreError(_) | matrix_sdk::Error::StateStore(_) => {
            Error::Internal
        }
        _ if error.as_uiaa_response().is_some() => Error::AuthenticationFailed,
        _ => Error::Upstream,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    use axum::{
        extract::Path,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use matrix_sdk::{
        authentication::matrix::MatrixSession, ruma::api::MatrixVersion, SessionMeta, SessionTokens,
    };
    use serde_json::{json, Value};

    async fn fixture(app: Router) -> (Client, tokio::task::JoinHandle<()>) {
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
        (client, server)
    }

    fn flow(step: Step) -> RecoveryFlow {
        RecoveryFlow {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            expires: Instant::now() + FLOW_LIFETIME,
            cancel_expiry: None,
            master_key: None,
            backup_revision: None,
            step,
        }
    }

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
            let (client, server) = fixture(Router::new().route(
                "/_matrix/client/v3/keys/device_signing/upload",
                post(move || async move { (StatusCode::UNAUTHORIZED, Json(challenge)) }),
            ))
            .await;
            let handle = client
                .encryption()
                .reset_cross_signing()
                .await
                .unwrap()
                .unwrap();
            let flow = flow(Step::Setup(handle));
            let (id, session_id) = (flow.id, flow.session_id);
            let mut pending = Some(flow);
            let mismatch = Command::Authenticate {
                flow_id: id,
                password: oauth.then(|| "fixture".to_owned()),
            };
            assert!(matches!(
                take_pending(&mut pending, session_id, &mismatch),
                Err(Error::WrongStep)
            ));
            let cancel = Command::Cancel(id);
            assert!(matches!(
                take_pending(&mut pending, Uuid::new_v4(), &cancel),
                Err(Error::FlowNotFound)
            ));
            assert!(take_pending(&mut pending, session_id, &cancel).is_ok());
            assert!(matches!(
                take_pending(&mut pending, session_id, &cancel),
                Err(Error::FlowNotFound)
            ));
            server.abort();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn confirmation_is_session_bound_single_use_and_expires() {
        let initial = flow(Step::ConfirmReset);
        let (id, session_id) = (initial.id, initial.session_id);
        let mut pending = Some(initial);
        assert!(matches!(
            reject_pending(&mut pending),
            Err(Error::FlowInProgress { retry_after: 300 })
        ));
        let confirm = Command::ConfirmReset(id);
        assert!(matches!(
            take_pending(&mut pending, Uuid::new_v4(), &confirm),
            Err(Error::FlowNotFound)
        ));
        assert!(matches!(
            take_pending(
                &mut pending,
                session_id,
                &Command::Authenticate {
                    flow_id: id,
                    password: None,
                }
            ),
            Err(Error::WrongStep)
        ));
        assert!(take_pending(&mut pending, session_id, &confirm).is_ok());
        assert!(matches!(
            take_pending(&mut pending, session_id, &confirm),
            Err(Error::FlowNotFound)
        ));
        let next = flow(Step::ConfirmReset);
        let (id, session_id) = (next.id, next.session_id);
        pending = Some(next);
        tokio::time::advance(FLOW_LIFETIME).await;
        assert!(matches!(
            take_pending(&mut pending, session_id, &Command::ConfirmReset(id)),
            Err(Error::FlowNotFound)
        ));
        assert!(pending.is_none());
    }

    #[test]
    fn only_a_browser_approval_timeout_reports_a_missing_approval() {
        assert!(matches!(
            authorization_error(matrix_sdk::Error::Timeout, true),
            Error::ApprovalNotReceived
        ));
        assert!(matches!(
            authorization_error(matrix_sdk::Error::Timeout, false),
            Error::Upstream
        ));
        assert!(matches!(
            authorization_error(matrix_sdk::Error::AuthenticationRequired, true),
            Error::Upstream
        ));
    }

    #[tokio::test]
    async fn a_missing_approval_changed_nothing_only_if_the_identity_is_the_same() {
        let answer = Arc::new(Mutex::new((StatusCode::OK, json!({ "master_keys": {} }))));
        let served = answer.clone();
        let (client, server) = fixture(Router::new().route(
            "/_matrix/client/v3/keys/query",
            post(move || {
                let (status, body) = served.lock().unwrap().clone();
                async move { (status, Json(body)) }
            }),
        ))
        .await;
        let settle =
            |before| settle_authorization(&client, Err(Error::ApprovalNotReceived), before);
        assert!(matches!(
            settle(None).await,
            Err(Error::ApprovalNotReceived)
        ));

        *answer.lock().unwrap() = (
            StatusCode::OK,
            json!({ "master_keys": { "@alice:localhost": {
                "user_id": "@alice:localhost",
                "usage": ["master"],
                "keys": { "ed25519:current": "current" }
            }}}),
        );
        assert!(matches!(
            settle(Some("current")).await,
            Err(Error::ApprovalNotReceived)
        ));
        for before in [Some("previous"), None] {
            assert!(matches!(settle(before).await, Err(Error::Upstream)));
        }

        // Neither a refused read nor an unusable identity shows what happened.
        for unreadable in [
            (
                StatusCode::FORBIDDEN,
                json!({"errcode": "M_FORBIDDEN", "error": "fixture"}),
            ),
            (
                StatusCode::OK,
                json!({ "master_keys": { "@alice:localhost": {
                    "user_id": "@alice:localhost",
                    "usage": ["self_signing"],
                    "keys": { "ed25519:current": "current" }
                }}}),
            ),
        ] {
            *answer.lock().unwrap() = unreadable;
            assert!(matches!(
                settle(Some("current")).await,
                Err(Error::Upstream)
            ));
            // Only a missing approval depends on that read.
            settle_authorization(&client, Ok(()), Some("current"))
                .await
                .unwrap();
            assert!(matches!(
                settle_authorization(&client, Err(Error::AuthenticationFailed), None).await,
                Err(Error::AuthenticationFailed)
            ));
        }
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn evict_releases_waiting_sdk_handle_and_account_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let lifecycle = super::super::tests::lifecycle_with(axon_core::SyncConfig {
            data_dir: dir.path().to_owned(),
            store_key: Some("test-key".to_owned()),
            ..axon_core::SyncConfig::default()
        })
        .await;
        let not_found = || async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode":"M_NOT_FOUND", "error":"fixture"})),
            )
        };
        let homeserver = Router::new()
            .route("/_matrix/client/versions", get(|| async {
                Json(json!({"versions":["v1.11"],"unstable_features":{"org.matrix.simplified_msc3575":true}}))
            }))
            .route("/_matrix/client/{version}/user/{user}/account_data/{event}", get(not_found))
            .route("/_matrix/client/{version}/room_keys/version", get(not_found))
            .route("/_matrix/client/{version}/keys/query", post(|| async {
                Json(json!({ "device_keys": {} }))
            }))
            .route("/_matrix/client/{version}/keys/device_signing/upload", post(|| async {
                (StatusCode::UNAUTHORIZED, Json(json!({
                    "session": "fixture",
                    "flows": [{"stages": ["m.login.password"]}]
                })))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let homeserver_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, homeserver).await.unwrap() });
        let user_id = format!("@recovery-{}:localhost", Uuid::new_v4());
        let account = lifecycle
            .store
            .upsert_account(&user_id, &homeserver_url)
            .await
            .unwrap();
        let account_id = account.account_id;
        lifecycle
            .store
            .set_account_matrix_session(account_id, "AXON", "fixture", "test-key")
            .await
            .unwrap();

        let session_id = Uuid::new_v4();
        let old_generation = lifecycle
            .manager
            .get_or_connect(account_id)
            .await
            .unwrap()
            .generation();
        let Outcome::Password { flow_id } = lifecycle
            .change_encryption_recovery(account_id, session_id, Command::Setup)
            .await
            .unwrap()
        else {
            panic!("expected password challenge");
        };
        lifecycle.manager.evict(account_id).await;
        // A cold reconnect derives keys for several encrypted SQLite stores,
        // which can outlast a short wait on a slow runner (issues 1626 and 1627).
        const RECONNECT_TIMEOUT: Duration = Duration::from_secs(30);
        let mut last_not_connected = None;
        let client = timeout(RECONNECT_TIMEOUT, async {
            loop {
                match lifecycle.manager.get_or_connect(account_id).await {
                    Ok(client) => break client,
                    Err(crate::error::GatewayError::NotConnected(msg)) => {
                        last_not_connected = Some(msg);
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "account did not reconnect within {}s after eviction{}",
                RECONNECT_TIMEOUT.as_secs(),
                last_not_connected
                    .as_deref()
                    .map(|msg| format!(": {msg}"))
                    .unwrap_or_default()
            )
        });
        assert_ne!(client.generation(), old_generation);
        drop(client);
        assert!(matches!(
            lifecycle
                .change_encryption_recovery(account_id, session_id, Command::Cancel(flow_id))
                .await,
            Err(Error::FlowNotFound)
        ));
        lifecycle.delete(account_id).await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn secret_storage_publication_returns_key_when_post_publish_reads_fail() {
        check_secret_storage_publication(false).await;
    }

    #[tokio::test]
    async fn secret_storage_publication_retries_confirmation_after_lost_put_response() {
        check_secret_storage_publication(true).await;
    }

    async fn check_secret_storage_publication(lose_put_response: bool) {
        let default_key = Arc::new(Mutex::new(None::<Value>));
        let put_count = Arc::new(AtomicUsize::new(0));
        let get_count = Arc::new(AtomicUsize::new(0));
        let published = default_key.clone();
        let readback = default_key.clone();
        let puts = put_count.clone();
        let gets = get_count.clone();
        let app = Router::new().route(
            "/_matrix/client/v3/user/{user}/account_data/{event_type}",
            get(move |Path((_, event_type)): Path<(String, String)>| {
                let readback = readback.clone();
                let gets = gets.clone();
                async move {
                    let content = readback
                        .lock()
                        .unwrap()
                        .clone()
                        .filter(|_| event_type == "m.secret_storage.default_key");
                    match content {
                        Some(content)
                            if gets.fetch_add(1, Ordering::Relaxed) > 0 && lose_put_response =>
                        {
                            (StatusCode::OK, Json(content))
                        }
                        Some(_) => (
                            StatusCode::BAD_GATEWAY,
                            Json(json!({"errcode": "M_UNKNOWN", "error": "fixture"})),
                        ),
                        None => (
                            StatusCode::NOT_FOUND,
                            Json(json!({"errcode": "M_NOT_FOUND", "error": "fixture"})),
                        ),
                    }
                }
            })
            .put(
                move |Path((_, event_type)): Path<(String, String)>, Json(body): Json<Value>| {
                    let published = published.clone();
                    let puts = puts.clone();
                    async move {
                        if event_type == "m.secret_storage.default_key" {
                            puts.fetch_add(1, Ordering::Relaxed);
                            *published.lock().unwrap() = Some(body);
                            if lose_put_response {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({"errcode": "M_UNKNOWN", "error": "fixture"})),
                                );
                            }
                        }
                        (StatusCode::OK, Json(json!({})))
                    }
                },
            ),
        );
        let (client, server) = fixture(app).await;
        // Let session restoration finish probing recovery before publishing.
        timeout(
            Duration::from_secs(5),
            client.encryption().wait_for_e2ee_initialization_tasks(),
        )
        .await
        .unwrap();
        let key = timeout(Duration::from_secs(5), publish_secret_storage(&client))
            .await
            .unwrap()
            .unwrap();
        assert!(!key.is_empty());
        assert!(default_key.lock().unwrap().is_some());
        assert_eq!(put_count.load(Ordering::Relaxed), 1);
        assert_eq!(
            get_count.load(Ordering::Relaxed),
            if lose_put_response { 2 } else { 0 }
        );
        server.abort();
    }
}
