//! Matrix OAuth client registration and durable reuse (ADR 0097).
//!
//! Registration is authorization-server state, not account state: one public
//! client ID is safely shared by every account using the same discovered
//! issuer, while access and refresh tokens remain encrypted per account.

use std::{sync::Arc, time::Duration};

use axon_core::MatrixOAuthConfig;
use axon_store::{MatrixOAuthRegistration, Store, StoreError};
use matrix_sdk::{
    authentication::oauth::{
        registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
        ClientId, OAuthSession,
    },
    ruma::{
        api::client::discovery::get_authorization_server_metadata::v1::AuthorizationServerMetadata,
        serde::Raw,
    },
    Client, SessionChange,
};
use sha2::Digest;
use tokio::sync::{broadcast, Mutex};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::bounded_body::{read_bounded_body, BoundedBodyError};
use crate::error::SyncError;

const MAX_STATIC_REGISTRATIONS: usize = 64;
const MAX_SERVER_URL_BYTES: usize = 2_048;
const MAX_CLIENT_ID_BYTES: usize = 512;
const MAX_OAUTH_METADATA_BYTES: usize = 64 * 1024;
const MAX_REGISTRATION_RESPONSE_BYTES: usize = 64 * 1024;
const PERSIST_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(5),
];
const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);
/// Bound on [`finish_refresh`]. Longer than the SDK's 30-second limit on the
/// request itself, so only a stuck task reaches it.
const REFRESH_LIMIT: Duration = Duration::from_secs(35);
/// The same bound once the run is cancelled. A logout or a shutdown is waiting
/// then, and gives the run 30 seconds in all.
const REFRESH_LIMIT_CANCELLED: Duration = Duration::from_secs(5);

/// Serializes the low-frequency lookup/register/write critical section.
///
/// A single lock is intentionally used instead of a per-issuer lock map: OAuth
/// registration happens only while starting a login flow, and a global lock is
/// naturally bounded while still preventing duplicate dynamic registrations.
#[derive(Clone)]
pub struct MatrixOAuthRegistrationManager {
    store: Store,
    config: MatrixOAuthConfig,
    registration_lock: Arc<Mutex<()>>,
}

impl MatrixOAuthRegistrationManager {
    pub fn new(store: Store, config: MatrixOAuthConfig) -> Self {
        Self {
            store,
            config,
            registration_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Discover the issuer, restore a durable/static public client ID, or
    /// dynamically register Axon and persist the result, then install the
    /// client ID on `client`.
    pub async fn prepare(&self, client: &Client) -> Result<ClientId, SyncError> {
        if client.oauth().client_id().is_some() {
            return Err(SyncError::MatrixOAuthLocalState);
        }
        let homeserver = client.homeserver();
        restore_after_resolving(client, async {
            let server = self.discover(&homeserver).await?;
            self.register(&homeserver, &server).await
        })
        .await
    }

    /// The first half of [`prepare`](Self::prepare): fetch and validate the
    /// homeserver's authorization-server metadata.
    ///
    /// Split from [`register`](Self::register) for a caller that talks to the
    /// authorization server itself (ADR 0117). Such a caller checks the
    /// metadata for the capability it needs before registering anything, so a
    /// server that lacks it is reported as unsupported whether or not it would
    /// also have refused registration, and no client is registered with a
    /// server Axon cannot use.
    pub(crate) async fn discover(
        &self,
        homeserver: &Url,
    ) -> Result<DiscoveredMatrixOAuthServer, SyncError> {
        validate_config(&self.config)?;
        let timeout = Duration::from_secs(self.config.request_timeout_secs);
        let http = reqwest::Client::builder()
            .user_agent(crate::client::user_agent())
            .connect_timeout(timeout.min(Duration::from_secs(5)))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| SyncError::MatrixOAuthConfiguration)?;
        let metadata = discover_metadata(&http, homeserver, timeout).await?;
        Ok(DiscoveredMatrixOAuthServer {
            metadata,
            http,
            timeout,
        })
    }

    /// Find or create the durable registration for the discovered issuer,
    /// without installing it on any client. Returns only once the client ID
    /// is persisted.
    ///
    /// The SDK accepts authentication data exactly once, so a caller that
    /// later hands it a complete session must not install the client ID
    /// separately first.
    pub(crate) async fn register(
        &self,
        homeserver: &Url,
        server: &DiscoveredMatrixOAuthServer,
    ) -> Result<ClientId, SyncError> {
        let metadata = &server.metadata;
        let issuer = metadata.issuer.clone();
        let issuer_url = issuer.as_str();
        if issuer_url.len() > MAX_SERVER_URL_BYTES
            || homeserver.as_str().len() > MAX_SERVER_URL_BYTES
        {
            return Err(SyncError::Sdk(
                "Matrix OAuth server URL is too long".to_owned(),
            ));
        }

        // Re-check durable state only after entering the critical section. Two
        // concurrent flows may discover together, but only one can register.
        let _guard = self.registration_lock.lock().await;
        if let Some(registration) = self.store.matrix_oauth_registration(issuer_url).await? {
            validate_client_id(&registration.client_id)
                .map_err(|_| SyncError::MatrixOAuthLocalState)?;
            let client_id = ClientId::new(registration.client_id.clone());
            // An operator-provided registration, or a server that cannot
            // register us again, has metadata Axon cannot refresh. A stored
            // row left over from a static registration the operator has since
            // removed has no fingerprint either, so it is refreshed here: with
            // no static entry for this server any more, a dynamic registration
            // is what the configuration asks for.
            let refreshable = static_client_id(&self.config, homeserver, &issuer)?.is_none()
                && metadata.registration_endpoint.is_some();
            let current =
                registration.metadata_hash.as_deref() == Some(client_metadata_hash()?.as_str());
            if !refreshable || current {
                tracing::debug!("restored persisted Matrix OAuth client registration");
                return Ok(client_id);
            }
            // The stored client was registered with different metadata (a new
            // logo, say), and the server shows what it holds. Register again,
            // but never let a failed refresh block a sign-in the stored client
            // can still serve. The old client stays valid for sessions that
            // already use it. A refresh the server keeps rejecting is retried
            // on every sign-in for now (#857).
            tracing::info!("persisted Matrix OAuth client registration predates the current client metadata; registering again");
            return match self.register_dynamic(&issuer, homeserver, server).await {
                Ok(fresh) => Ok(fresh),
                Err(error) => {
                    tracing::warn!(
                        phase = "oauth_registration",
                        %error,
                        "could not refresh the Matrix OAuth client registration; keeping the stored client"
                    );
                    Ok(client_id)
                }
            };
        }

        if let Some(client_id) = static_client_id(&self.config, homeserver, &issuer)? {
            self.persist(&issuer, homeserver, &client_id, None).await?;
            tracing::info!("restored operator-provided Matrix OAuth client registration");
            return Ok(client_id);
        }

        self.register_dynamic(&issuer, homeserver, server).await
    }

    /// Register Axon with the server's dynamic registration endpoint and
    /// persist the result with the metadata fingerprint it was made with.
    async fn register_dynamic(
        &self,
        issuer: &Url,
        homeserver: &Url,
        server: &DiscoveredMatrixOAuthServer,
    ) -> Result<ClientId, SyncError> {
        let DiscoveredMatrixOAuthServer {
            metadata,
            http,
            timeout,
        } = server;
        let timeout = *timeout;
        let registration_endpoint = metadata.registration_endpoint.clone().ok_or_else(|| {
            SyncError::Sdk(
                "Matrix OAuth server does not advertise dynamic client registration and no static client ID matches"
                    .to_owned(),
            )
        })?;
        let client_metadata = client_metadata().map_err(|_| SyncError::MatrixOAuthLocalState)?;
        let body = client_metadata.json().get().as_bytes().to_vec();
        let response = http
            .post(registration_endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|err| {
                oauth_http_error("oauth_registration", "dynamic registration", timeout, err)
            })?;
        if !response.status().is_success() {
            tracing::warn!(
                phase = "oauth_registration",
                error_class = "upstream",
                http_status = response.status().as_u16(),
                "Matrix OAuth dynamic registration failed"
            );
            return Err(SyncError::Sdk(format!(
                "Matrix OAuth dynamic registration returned HTTP {}",
                response.status()
            )));
        }
        let body = bounded_body(response, MAX_REGISTRATION_RESPONSE_BYTES).await?;
        let response: matrix_sdk::authentication::oauth::registration::ClientRegistrationResponse =
            serde_json::from_slice(&body).map_err(|err| {
                tracing::warn!(
                    phase = "oauth_registration",
                    error_class = "invalid_response",
                    "Matrix OAuth dynamic registration response was invalid"
                );
                SyncError::Sdk(format!("invalid Matrix OAuth registration response: {err}"))
            })?;
        validate_client_id(response.client_id.as_str()).inspect_err(|_| {
            tracing::warn!(
                phase = "oauth_registration",
                error_class = "invalid_response",
                "Matrix OAuth dynamic registration returned an invalid client ID"
            );
        })?;
        self.persist(
            issuer,
            homeserver,
            &response.client_id,
            Some(client_metadata_hash()?),
        )
        .await?;
        tracing::info!("dynamically registered Matrix OAuth client");
        Ok(response.client_id)
    }

    async fn persist(
        &self,
        issuer: &Url,
        homeserver: &Url,
        client_id: &ClientId,
        metadata_hash: Option<String>,
    ) -> Result<(), SyncError> {
        validate_client_id(client_id.as_str()).map_err(|_| SyncError::MatrixOAuthLocalState)?;
        self.store
            .upsert_matrix_oauth_registration(&MatrixOAuthRegistration {
                issuer_url: issuer.to_string(),
                homeserver_url: homeserver.to_string(),
                client_id: client_id.as_str().to_owned(),
                metadata_hash,
            })
            .await?;
        Ok(())
    }
}

/// A homeserver's validated authorization-server metadata.
pub(crate) struct DiscoveredMatrixOAuthServer {
    pub(crate) metadata: AuthorizationServerMetadata,
    /// The client discovery used, for further requests to the same server
    /// under the same bounds: connect and total timeouts, redirects disabled.
    pub(crate) http: reqwest::Client,
    timeout: Duration,
}

/// Install a client ID on `client` only after it has been resolved, which
/// includes persisting it. A failure leaves the client untouched, so the same
/// client can retry; the SDK would panic on a second installation.
async fn restore_after_resolving(
    client: &Client,
    resolve: impl std::future::Future<Output = Result<ClientId, SyncError>>,
) -> Result<ClientId, SyncError> {
    let client_id = resolve.await?;
    client.oauth().restore_registered_client(client_id.clone());
    Ok(client_id)
}

async fn discover_metadata(
    http: &reqwest::Client,
    homeserver: &Url,
    timeout: Duration,
) -> Result<AuthorizationServerMetadata, SyncError> {
    let stable = homeserver
        .join("/_matrix/client/v1/auth_metadata")
        .map_err(|err| SyncError::Sdk(format!("invalid Matrix OAuth discovery URL: {err}")))?;
    let unstable = homeserver
        .join("/_matrix/client/unstable/org.matrix.msc2965/auth_metadata")
        .map_err(|err| SyncError::Sdk(format!("invalid Matrix OAuth discovery URL: {err}")))?;

    let mut response = http
        .get(stable)
        .send()
        .await
        .map_err(|err| oauth_http_error("oauth_discovery", "discovery", timeout, err))?;
    let stable_status = response.status();
    if stable_status == reqwest::StatusCode::NOT_FOUND {
        response = http
            .get(unstable)
            .send()
            .await
            .map_err(|err| oauth_http_error("oauth_discovery", "discovery", timeout, err))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::warn!(
                phase = "oauth_discovery",
                error_class = "unsupported",
                stable_http_status = stable_status.as_u16(),
                unstable_http_status = response.status().as_u16(),
                "homeserver does not advertise Matrix OAuth authentication"
            );
            return Err(SyncError::MatrixOAuthUnavailable);
        }
    }
    if !response.status().is_success() {
        tracing::warn!(
            phase = "oauth_discovery",
            error_class = "upstream",
            endpoint = if stable_status == reqwest::StatusCode::NOT_FOUND {
                "unstable"
            } else {
                "stable"
            },
            http_status = response.status().as_u16(),
            "Matrix OAuth discovery failed"
        );
        return Err(SyncError::Sdk(format!(
            "Matrix OAuth discovery returned HTTP {}",
            response.status()
        )));
    }
    let body = bounded_body(response, MAX_OAUTH_METADATA_BYTES).await?;
    let raw: Raw<AuthorizationServerMetadata> = serde_json::from_slice(&body).map_err(|err| {
        tracing::warn!(
            phase = "oauth_discovery",
            error_class = "invalid_response",
            "Matrix OAuth discovery response was invalid"
        );
        SyncError::Sdk(format!("invalid Matrix OAuth metadata: {err}"))
    })?;
    let metadata = raw.deserialize().map_err(|err| {
        tracing::warn!(
            phase = "oauth_discovery",
            error_class = "invalid_metadata",
            "Matrix OAuth discovery metadata was invalid"
        );
        SyncError::Sdk(format!("invalid Matrix OAuth metadata: {err}"))
    })?;
    validate_metadata_urls(homeserver, &metadata).inspect_err(|_| {
        tracing::warn!(
            phase = "oauth_discovery",
            error_class = "unsafe_metadata",
            "Matrix OAuth discovery metadata contains unsafe URLs"
        );
    })?;
    Ok(metadata)
}

fn validate_metadata_urls(
    homeserver: &Url,
    metadata: &AuthorizationServerMetadata,
) -> Result<(), SyncError> {
    if homeserver.scheme() == "http" {
        metadata
            .insecure_validate_urls()
            .map_err(|err| SyncError::Sdk(format!("invalid Matrix OAuth metadata: {err}")))?;
    } else {
        metadata
            .validate_urls()
            .map_err(|err| SyncError::Sdk(format!("invalid Matrix OAuth metadata: {err}")))?;
    }
    Ok(())
}

async fn bounded_body(response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, SyncError> {
    read_bounded_body(response, max_bytes)
        .await
        .map_err(|error| match error {
            BoundedBodyError::TooLarge => SyncError::Sdk(format!(
                "Matrix OAuth response exceeds the {max_bytes}-byte limit"
            )),
            BoundedBodyError::Transport(err) => {
                SyncError::Sdk(format!("reading Matrix OAuth response: {err}"))
            }
        })
}

fn oauth_http_error(
    phase: &'static str,
    operation: &str,
    timeout: Duration,
    err: reqwest::Error,
) -> SyncError {
    if err.is_timeout() {
        tracing::warn!(
            phase,
            error_class = "timeout",
            "Matrix OAuth request timed out"
        );
        SyncError::Sdk(format!(
            "Matrix OAuth {operation} timed out after {} seconds",
            timeout.as_secs()
        ))
    } else {
        tracing::warn!(
            phase,
            error_class = "network",
            "Matrix OAuth request failed"
        );
        SyncError::Sdk(format!("Matrix OAuth {operation} request failed: {err}"))
    }
}

fn validate_client_id(client_id: &str) -> Result<(), SyncError> {
    if client_id.is_empty() || client_id.len() > MAX_CLIENT_ID_BYTES {
        return Err(SyncError::Sdk(
            "Matrix OAuth client_id has an invalid length".to_owned(),
        ));
    }
    Ok(())
}

fn validate_config(config: &MatrixOAuthConfig) -> Result<(), SyncError> {
    if config.request_timeout_secs == 0 {
        return Err(SyncError::MatrixOAuthConfiguration);
    }
    if config.static_registrations.len() > MAX_STATIC_REGISTRATIONS {
        return Err(SyncError::MatrixOAuthConfiguration);
    }
    for registration in config.static_registrations.values() {
        if registration.server_url.len() > MAX_SERVER_URL_BYTES {
            return Err(SyncError::MatrixOAuthConfiguration);
        }
        validate_client_id(&registration.client_id)
            .map_err(|_| SyncError::MatrixOAuthConfiguration)?;
    }
    Ok(())
}

fn static_client_id(
    config: &MatrixOAuthConfig,
    homeserver: &Url,
    issuer: &Url,
) -> Result<Option<ClientId>, SyncError> {
    for registration in config.static_registrations.values() {
        let server_url = Url::parse(&registration.server_url)
            .map_err(|_| SyncError::MatrixOAuthConfiguration)?;
        if server_url == *homeserver || server_url == *issuer {
            return Ok(Some(ClientId::new(registration.client_id.clone())));
        }
    }
    Ok(None)
}

/// Icon MAS shows beside Axon sessions. Must stay publicly fetchable over HTTPS
/// (`/raw/` redirects to the image bytes; `/blob/` is an HTML page), and on the
/// same host as the `client_uri` in [`client_metadata`]: MAS refuses
/// registration with a 400 when the two differ. Repointing it only affects
/// clients registered afterwards. Moving it off the `main` branch layout, to a
/// stable Pages URL, is tracked in #858.
const CLIENT_LOGO_URI: &str =
    "https://github.com/matrix-axon/matrix-axon/raw/main/docs/brand/axon-mark-light.png";

fn client_metadata() -> Result<Raw<ClientMetadata>, SyncError> {
    let client_uri = Url::parse("https://github.com/matrix-axon/matrix-axon")
        .map_err(|err| SyncError::Sdk(format!("invalid built-in OAuth client URI: {err}")))?;
    let logo_uri = Url::parse(CLIENT_LOGO_URI)
        .map_err(|err| SyncError::Sdk(format!("invalid built-in OAuth logo URI: {err}")))?;
    let mut metadata = ClientMetadata::new(
        ApplicationType::Native,
        vec![OAuthGrantType::DeviceCode],
        Localized::new(client_uri, None),
    );
    metadata.client_name = Some(Localized::new("Axon".to_owned(), None));
    metadata.logo_uri = Some(Localized::new(logo_uri, None));
    Raw::new(&metadata)
        .map_err(|err| SyncError::Sdk(format!("serializing OAuth client metadata: {err}")))
}

/// Fingerprint of [`client_metadata`], stored beside a dynamic registration so
/// a later build that registers different metadata can tell the stored client
/// is out of date. See [`fingerprint_metadata_json`] for what it covers.
fn client_metadata_hash() -> Result<String, SyncError> {
    let metadata = client_metadata().map_err(|_| SyncError::MatrixOAuthLocalState)?;
    fingerprint_metadata_json(metadata.json().get())
}

/// SHA-256, lowercase hex, of a metadata JSON object with its top-level keys in
/// sorted order. The order the SDK's serializer emits fields in is not part of
/// the metadata, so a matrix-sdk bump that reorders them must not make every
/// install register again; a field that is added, removed or changed still does.
fn fingerprint_metadata_json(json: &str) -> Result<String, SyncError> {
    let fields: std::collections::BTreeMap<String, serde_json::Value> =
        serde_json::from_str(json).map_err(|_| SyncError::MatrixOAuthLocalState)?;
    let canonical = serde_json::to_vec(&fields).map_err(|_| SyncError::MatrixOAuthLocalState)?;
    Ok(format!("{:x}", sha2::Sha256::digest(canonical)))
}

/// Wait for a token refresh that is still running to finish.
///
/// The SDK refreshes in a task of its own, which outlives the request that
/// needed it. The server may already have replaced the stored refresh token,
/// and may end the session when it sees the old one. Call this after the run's
/// requests have stopped and before its [`watch_session_changes`] does its
/// final flush.
pub(crate) async fn finish_refresh(client: &Client, account_id: Uuid, cancel: &CancellationToken) {
    let limit = async {
        tokio::select! {
            () = tokio::time::sleep(REFRESH_LIMIT) => {}
            () = async {
                cancel.cancelled().await;
                tokio::time::sleep(REFRESH_LIMIT_CANCELLED).await;
            } => {}
        }
    };
    tokio::select! {
        biased;
        () = client.wait_for_token_refresh() => {}
        () = limit => tracing::warn!(
            %account_id,
            "a Matrix OAuth token refresh did not finish before sync stopped; the account may need a new sign-in"
        ),
    }
}

/// Persist the newest OAuth session after every SDK refresh notification.
///
/// The caller creates `changes` before starting sync, closing the normal
/// subscribe/refresh race. The initial full snapshot also heals a refresh that
/// happened earlier through a lazily connected gateway client. Only this one
/// task writes refresh snapshots for an account run, so an older retry cannot
/// overwrite a newer rotation.
pub(crate) async fn watch_session_changes(
    client: Client,
    store: Store,
    account_id: Uuid,
    store_key: String,
    mut changes: broadcast::Receiver<SessionChange>,
    cancel: CancellationToken,
) {
    let _ = persist_latest_with_retry(&client, &store, account_id, &store_key, &cancel).await;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            change = changes.recv() => match change {
                Ok(SessionChange::TokensRefreshed) => {
                    if persist_latest_with_retry(
                        &client,
                        &store,
                        account_id,
                        &store_key,
                        &cancel,
                    ).await {
                        tracing::info!(
                            %account_id,
                            "Matrix OAuth tokens refreshed and persisted"
                        );
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let _ = persist_latest_with_retry(
                        &client,
                        &store,
                        account_id,
                        &store_key,
                        &cancel,
                    ).await;
                }
                // `run_account` ends the run and decides (ADR 0154). There is
                // nothing new to store.
                Ok(SessionChange::UnknownToken(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    // Revocation and process shutdown can race a final refresh. Flush the
    // newest in-memory snapshot, but never let database trouble wedge teardown.
    let flush_cancel = CancellationToken::new();
    let flush = persist_latest_with_retry(&client, &store, account_id, &store_key, &flush_cancel);
    if tokio::time::timeout(SHUTDOWN_FLUSH_TIMEOUT, flush)
        .await
        .is_err()
    {
        tracing::warn!(
            %account_id,
            timeout_secs = SHUTDOWN_FLUSH_TIMEOUT.as_secs(),
            "timed out flushing Matrix OAuth session during shutdown"
        );
    }
}

async fn persist_latest_with_retry(
    client: &Client,
    store: &Store,
    account_id: Uuid,
    store_key: &str,
    cancel: &CancellationToken,
) -> bool {
    let mut degraded = false;
    for (attempt, retry_delay) in PERSIST_RETRY_DELAYS
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None))
        .enumerate()
    {
        let Some(session) = client.oauth().full_session() else {
            tracing::warn!(%account_id, "OAuth session snapshot is unavailable");
            return false;
        };
        match persist_snapshot(store, account_id, store_key, session).await {
            Ok(()) => {
                if degraded {
                    tracing::info!(
                        %account_id,
                        "Matrix OAuth session durability recovered"
                    );
                }
                return true;
            }
            Err(SyncError::Store(StoreError::OAuthSessionNotCurrent)) => {
                tracing::debug!(
                    %account_id,
                    "stopped persisting an OAuth session that is no longer current"
                );
                return false;
            }
            Err(err) => match retry_delay {
                Some(delay) => {
                    if !degraded {
                        degraded = true;
                        tracing::warn!(
                            %account_id,
                            error = %err,
                            "Matrix OAuth session durability degraded; retrying latest snapshot"
                        );
                    }
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return false,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
                None => {
                    tracing::error!(
                        %account_id,
                        error = %err,
                        attempts = attempt + 1,
                        "failed to persist refreshed Matrix OAuth session; a crash may require fresh login"
                    );
                    return false;
                }
            },
        }
    }
    false
}

async fn persist_snapshot(
    store: &Store,
    account_id: Uuid,
    store_key: &str,
    session: OAuthSession,
) -> Result<(), SyncError> {
    let refresh_token = session.user.tokens.refresh_token.ok_or_else(|| {
        SyncError::Sdk("Matrix OAuth session snapshot has no refresh token".to_owned())
    })?;
    store
        .update_account_oauth_session(
            account_id,
            &session.user.tokens.access_token,
            &refresh_token,
            session.client_id.as_str(),
            store_key,
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::MatrixOAuthStaticRegistration;
    use axum::{
        extract::State,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn static_registration_matches_normalized_homeserver_or_issuer() {
        let config = MatrixOAuthConfig {
            static_registrations: std::collections::BTreeMap::from([(
                "mas".to_owned(),
                MatrixOAuthStaticRegistration {
                    server_url: "https://issuer.example".to_owned(),
                    client_id: "static-client".to_owned(),
                },
            )]),
            ..MatrixOAuthConfig::default()
        };
        let client_id = static_client_id(
            &config,
            &Url::parse("https://hs.example/").unwrap(),
            &Url::parse("https://issuer.example/").unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(client_id.as_str(), "static-client");
    }

    #[test]
    fn static_registration_limits_fail_before_network_use() {
        let config = MatrixOAuthConfig {
            request_timeout_secs: 0,
            ..MatrixOAuthConfig::default()
        };
        assert!(matches!(
            validate_config(&config),
            Err(SyncError::MatrixOAuthConfiguration)
        ));

        let config = MatrixOAuthConfig {
            static_registrations: (0..=MAX_STATIC_REGISTRATIONS)
                .map(|n| {
                    (
                        format!("registration-{n}"),
                        MatrixOAuthStaticRegistration {
                            server_url: format!("https://issuer-{n}.example/"),
                            client_id: format!("client-{n}"),
                        },
                    )
                })
                .collect(),
            ..MatrixOAuthConfig::default()
        };
        assert!(matches!(
            validate_config(&config),
            Err(SyncError::MatrixOAuthConfiguration)
        ));
    }

    #[test]
    fn client_metadata_requests_device_code_with_refresh() {
        let raw = client_metadata().unwrap();
        let json: serde_json::Value = serde_json::from_str(raw.json().get()).unwrap();
        assert_eq!(json["application_type"], "native");
        assert_eq!(json["client_name"], "Axon");
        assert_eq!(json["logo_uri"], CLIENT_LOGO_URI);
        assert_eq!(
            Url::parse(json["logo_uri"].as_str().unwrap())
                .unwrap()
                .host(),
            Url::parse(json["client_uri"].as_str().unwrap())
                .unwrap()
                .host(),
            "MAS requires logo_uri and client_uri on the same host"
        );
        assert_eq!(
            json["grant_types"],
            serde_json::json!([
                "refresh_token",
                "urn:ietf:params:oauth:grant-type:device_code"
            ])
        );
    }

    #[test]
    fn secure_homeserver_rejects_insecure_authorization_server_metadata() {
        let raw: Raw<AuthorizationServerMetadata> = serde_json::from_value(serde_json::json!({
            "issuer": "http://auth.example.org/",
            "authorization_endpoint": "http://auth.example.org/authorize",
            "token_endpoint": "http://auth.example.org/token",
            "response_types_supported": ["code"],
            "response_modes_supported": ["query", "fragment"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "revocation_endpoint": "http://auth.example.org/revoke",
            "code_challenge_methods_supported": ["S256"],
            "device_authorization_endpoint": "http://auth.example.org/device"
        }))
        .unwrap();
        let metadata = raw.deserialize().unwrap();
        let error = validate_metadata_urls(
            &Url::parse("https://homeserver.example.org/").unwrap(),
            &metadata,
        )
        .unwrap_err();

        assert!(error.to_string().to_lowercase().contains("https"));
    }

    #[derive(Clone)]
    struct OAuthMockState {
        base_url: String,
        registration_calls: Arc<AtomicUsize>,
        /// Answer registration requests with a 500 while set.
        fail_registration: Arc<AtomicBool>,
    }

    async fn versions() -> Json<serde_json::Value> {
        Json(serde_json::json!({
            "versions": ["v1.15"],
            "unstable_features": {}
        }))
    }

    async fn auth_metadata(State(state): State<OAuthMockState>) -> Json<serde_json::Value> {
        let base = state.base_url.trim_end_matches('/');
        Json(serde_json::json!({
            "issuer": format!("{base}/"),
            "authorization_endpoint": format!("{base}/authorize"),
            "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query", "fragment"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "revocation_endpoint": format!("{base}/revoke"),
            "code_challenge_methods_supported": ["S256"],
            "device_authorization_endpoint": format!("{base}/device")
        }))
    }

    async fn register_client(
        State(state): State<OAuthMockState>,
        Json(metadata): Json<serde_json::Value>,
    ) -> Result<Json<serde_json::Value>, axum::http::StatusCode> {
        assert_eq!(metadata["application_type"], "native");
        assert_eq!(metadata["client_name"], "Axon");
        assert_eq!(metadata["logo_uri"], CLIENT_LOGO_URI);
        let call = state.registration_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if state.fail_registration.load(Ordering::SeqCst) {
            return Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        }
        // A distinct ID per call, so a test can tell which registration it got.
        let client_id = if call == 1 {
            "dynamic-client".to_owned()
        } else {
            format!("dynamic-client-{call}")
        };
        Ok(Json(serde_json::json!({ "client_id": client_id })))
    }

    async fn refresh_token() -> Json<serde_json::Value> {
        Json(serde_json::json!({
            "access_token": "access-2",
            "refresh_token": "refresh-2",
            "token_type": "Bearer",
            "expires_in": 300
        }))
    }

    #[tokio::test]
    async fn oversized_discovery_metadata_is_rejected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/_matrix/client/v1/auth_metadata",
            get(|| async { vec![b'x'; MAX_OAUTH_METADATA_BYTES + 1] }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let err = discover_metadata(
            &http,
            &Url::parse(&base_url).unwrap(),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("65536-byte limit"));
        server.abort();
    }

    #[tokio::test]
    async fn missing_stable_and_unstable_metadata_is_unsupported() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/_matrix/client/v1/auth_metadata",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/_matrix/client/unstable/org.matrix.msc2965/auth_metadata",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();

        let error = discover_metadata(
            &http,
            &Url::parse(&base_url).unwrap(),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, SyncError::MatrixOAuthUnavailable));
        server.abort();
    }

    #[tokio::test]
    async fn persistence_failure_leaves_registration_retryable() {
        let client = Client::builder()
            .homeserver_url("https://homeserver.example.org/")
            .build()
            .await
            .unwrap();
        let client_id = ClientId::new("public-client".to_owned());

        let error = restore_after_resolving(&client, async {
            Err(SyncError::Store(StoreError::InvalidAccountSession(
                "forced persistence failure".to_owned(),
            )))
        })
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            SyncError::Store(StoreError::InvalidAccountSession(_))
        ));
        assert!(client.oauth().client_id().is_none());

        restore_after_resolving(&client, async { Ok(client_id.clone()) })
            .await
            .unwrap();
        assert_eq!(
            client.oauth().client_id().unwrap().as_str(),
            client_id.as_str()
        );
    }

    #[test]
    fn metadata_fingerprint_ignores_field_order_but_not_content() {
        let fingerprint = |json| fingerprint_metadata_json(json).unwrap();
        assert_eq!(
            fingerprint(r#"{"client_name":"Axon","logo_uri":"https://a.example/l.png"}"#),
            fingerprint(r#"{"logo_uri":"https://a.example/l.png","client_name":"Axon"}"#),
        );
        assert_ne!(
            fingerprint(r#"{"client_name":"Axon","logo_uri":"https://a.example/l.png"}"#),
            fingerprint(r#"{"client_name":"Axon","logo_uri":"https://a.example/m.png"}"#),
        );
        assert_ne!(
            fingerprint(r#"{"client_name":"Axon"}"#),
            fingerprint(r#"{"client_name":"Axon","logo_uri":"https://a.example/l.png"}"#),
        );
        assert!(fingerprint_metadata_json("not json").is_err());
    }

    #[test]
    fn client_metadata_hash_is_a_stable_sha256_hex_digest() {
        let hash = client_metadata_hash().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(hash, client_metadata_hash().unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn stale_dynamic_registration_is_refreshed_without_blocking_sign_in() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/", listener.local_addr().unwrap());
        let registration_calls = Arc::new(AtomicUsize::new(0));
        let fail_registration = Arc::new(AtomicBool::new(false));
        let state = OAuthMockState {
            base_url: base_url.clone(),
            registration_calls: registration_calls.clone(),
            fail_registration: fail_registration.clone(),
        };
        let app = Router::new()
            .route("/_matrix/client/versions", get(versions))
            .route("/_matrix/client/v1/auth_metadata", get(auth_metadata))
            .route(
                "/_matrix/client/unstable/org.matrix.msc2965/auth_metadata",
                get(auth_metadata),
            )
            .route("/register", post(register_client))
            .with_state(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let store = Store::connect(&database_url, 5).await.unwrap();
        let clear = || async {
            sqlx_core::query::query("DELETE FROM matrix_oauth_registrations WHERE issuer_url = $1")
                .bind(&base_url)
                .execute(store.pool())
                .await
                .unwrap();
        };
        let prepare = |config: MatrixOAuthConfig| {
            let store = store.clone();
            let base_url = base_url.clone();
            async move {
                let client = Client::builder()
                    .homeserver_url(&base_url)
                    .handle_refresh_tokens()
                    .build()
                    .await
                    .unwrap();
                MatrixOAuthRegistrationManager::new(store, config)
                    .prepare(&client)
                    .await
                    .unwrap()
                    .as_str()
                    .to_owned()
            }
        };
        let stored = || async {
            store
                .matrix_oauth_registration(&base_url)
                .await
                .unwrap()
                .unwrap()
        };
        clear().await;

        // A fresh registration records the metadata it was made with, and a
        // matching one is reused without another request.
        assert_eq!(
            prepare(MatrixOAuthConfig::default()).await,
            "dynamic-client"
        );
        assert_eq!(
            stored().await.metadata_hash.as_deref(),
            Some(client_metadata_hash().unwrap().as_str())
        );
        assert_eq!(
            prepare(MatrixOAuthConfig::default()).await,
            "dynamic-client"
        );
        assert_eq!(registration_calls.load(Ordering::SeqCst), 1);

        // A row from before the fingerprint existed is stale. If the server
        // refuses the refresh, sign-in carries on with the stored client and
        // the row is untouched, so the next sign-in tries again.
        sqlx_core::query::query(
            "UPDATE matrix_oauth_registrations SET metadata_hash = NULL WHERE issuer_url = $1",
        )
        .bind(&base_url)
        .execute(store.pool())
        .await
        .unwrap();
        fail_registration.store(true, Ordering::SeqCst);
        assert_eq!(
            prepare(MatrixOAuthConfig::default()).await,
            "dynamic-client"
        );
        assert_eq!(registration_calls.load(Ordering::SeqCst), 2);
        let unchanged = stored().await;
        assert_eq!(unchanged.client_id, "dynamic-client");
        assert_eq!(unchanged.metadata_hash, None);

        // Once the server cooperates the stale row is replaced.
        fail_registration.store(false, Ordering::SeqCst);
        assert_eq!(
            prepare(MatrixOAuthConfig::default()).await,
            "dynamic-client-3"
        );
        assert_eq!(registration_calls.load(Ordering::SeqCst), 3);
        let refreshed = stored().await;
        assert_eq!(refreshed.client_id, "dynamic-client-3");
        assert_eq!(
            refreshed.metadata_hash.as_deref(),
            Some(client_metadata_hash().unwrap().as_str())
        );

        // An operator-provided registration has metadata Axon does not own, so
        // it is never registered again, whatever its stored fingerprint.
        sqlx_core::query::query(
            "UPDATE matrix_oauth_registrations SET client_id = 'static-client', \
             metadata_hash = NULL WHERE issuer_url = $1",
        )
        .bind(&base_url)
        .execute(store.pool())
        .await
        .unwrap();
        let static_config = MatrixOAuthConfig {
            static_registrations: std::collections::BTreeMap::from([(
                "test-mas".to_owned(),
                MatrixOAuthStaticRegistration {
                    server_url: base_url.clone(),
                    client_id: "static-client".to_owned(),
                },
            )]),
            ..MatrixOAuthConfig::default()
        };
        assert_eq!(prepare(static_config).await, "static-client");
        assert_eq!(registration_calls.load(Ordering::SeqCst), 3);

        clear().await;
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn dynamic_registration_is_persisted_and_reused_by_issuer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/", listener.local_addr().unwrap());
        let registration_calls = Arc::new(AtomicUsize::new(0));
        let state = OAuthMockState {
            base_url: base_url.clone(),
            registration_calls: registration_calls.clone(),
            fail_registration: Arc::new(AtomicBool::new(false)),
        };
        let app = Router::new()
            .route("/_matrix/client/versions", get(versions))
            .route("/_matrix/client/v1/auth_metadata", get(auth_metadata))
            .route(
                "/_matrix/client/unstable/org.matrix.msc2965/auth_metadata",
                get(auth_metadata),
            )
            .route("/register", post(register_client))
            .route("/token", post(refresh_token))
            .with_state(state);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
        let store = Store::connect(&database_url, 5).await.unwrap();
        sqlx_core::query::query("DELETE FROM matrix_oauth_registrations WHERE issuer_url = $1")
            .bind(&base_url)
            .execute(store.pool())
            .await
            .unwrap();
        let registrations =
            MatrixOAuthRegistrationManager::new(store.clone(), MatrixOAuthConfig::default());

        let first = Client::builder()
            .homeserver_url(&base_url)
            .handle_refresh_tokens()
            .build()
            .await
            .unwrap();
        let client_id = registrations.prepare(&first).await.unwrap();
        assert_eq!(client_id.as_str(), "dynamic-client");
        assert_eq!(registration_calls.load(Ordering::SeqCst), 1);

        let second = Client::builder()
            .homeserver_url(&base_url)
            .handle_refresh_tokens()
            .build()
            .await
            .unwrap();
        let client_id = registrations.prepare(&second).await.unwrap();
        assert_eq!(client_id.as_str(), "dynamic-client");
        assert_eq!(registration_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            second.oauth().client_id().unwrap().as_str(),
            "dynamic-client"
        );

        let persisted = store
            .matrix_oauth_registration(&base_url)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.homeserver_url, base_url);
        assert_eq!(persisted.client_id, "dynamic-client");

        sqlx_core::query::query("DELETE FROM matrix_oauth_registrations WHERE issuer_url = $1")
            .bind(&persisted.issuer_url)
            .execute(store.pool())
            .await
            .unwrap();
        let static_registrations = MatrixOAuthRegistrationManager::new(
            store.clone(),
            MatrixOAuthConfig {
                static_registrations: std::collections::BTreeMap::from([(
                    "test-mas".to_owned(),
                    MatrixOAuthStaticRegistration {
                        server_url: base_url.clone(),
                        client_id: "static-client".to_owned(),
                    },
                )]),
                ..MatrixOAuthConfig::default()
            },
        );
        let static_client = Client::builder()
            .homeserver_url(&base_url)
            .build()
            .await
            .unwrap();
        let static_client_id = static_registrations.prepare(&static_client).await.unwrap();
        assert_eq!(static_client_id.as_str(), "static-client");
        assert_eq!(registration_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store
                .matrix_oauth_registration(&base_url)
                .await
                .unwrap()
                .unwrap()
                .client_id,
            "static-client"
        );

        // A real SDK refresh signal rotates both encrypted tokens through the
        // supervised persister, and the resulting snapshot is restart-ready.
        let user_id = format!("@oauth-{}:example.org", Uuid::new_v4());
        let account = store.upsert_account(&user_id, &base_url).await.unwrap();
        store
            .set_account_oauth_session(
                account.account_id,
                "OAUTHDEVICE",
                "access-1",
                "refresh-1",
                "dynamic-client",
                "store-key",
            )
            .await
            .unwrap();
        let refreshing = Client::builder()
            .homeserver_url(&base_url)
            .handle_refresh_tokens()
            .build()
            .await
            .unwrap();
        refreshing
            .oauth()
            .restore_session(
                OAuthSession {
                    client_id: ClientId::new("dynamic-client".to_owned()),
                    user: matrix_sdk::authentication::oauth::UserSession {
                        meta: matrix_sdk::SessionMeta {
                            user_id: user_id.as_str().try_into().unwrap(),
                            device_id: "OAUTHDEVICE".into(),
                        },
                        tokens: matrix_sdk::SessionTokens {
                            access_token: "access-1".to_owned(),
                            refresh_token: Some("refresh-1".to_owned()),
                        },
                    },
                },
                matrix_sdk::store::RoomLoadSettings::default(),
            )
            .await
            .unwrap();
        let changes = refreshing.subscribe_to_session_changes();
        let cancel = CancellationToken::new();
        let watcher = tokio::spawn(watch_session_changes(
            refreshing.clone(),
            store.clone(),
            account.account_id,
            "store-key".to_owned(),
            changes,
            cancel.clone(),
        ));
        refreshing.oauth().refresh_access_token().await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let rotated = match store
                    .account_session(account.account_id, "store-key")
                    .await
                    .unwrap()
                {
                    Some(axon_store::StoredAccountSession::OAuth {
                        access_token,
                        refresh_token,
                        ..
                    }) => access_token == "access-2" && refresh_token == "refresh-2",
                    _ => false,
                };
                if rotated {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("refresh snapshot persisted");
        cancel.cancel();
        watcher.await.unwrap();

        let updated_account = store
            .get_account(account.account_id)
            .await
            .unwrap()
            .unwrap();
        let stored_session = store
            .account_session(account.account_id, "store-key")
            .await
            .unwrap()
            .unwrap();
        let restarted = Client::builder()
            .homeserver_url(&base_url)
            .handle_refresh_tokens()
            .build()
            .await
            .unwrap();
        crate::client::restore(&restarted, &updated_account, stored_session)
            .await
            .unwrap();
        let restarted_session = restarted.oauth().full_session().unwrap();
        assert_eq!(restarted_session.user.tokens.access_token, "access-2");
        assert_eq!(
            restarted_session.user.tokens.refresh_token.as_deref(),
            Some("refresh-2")
        );

        // A lifecycle transition is permanent, not a transient durability
        // failure. The persister must return immediately rather than consuming
        // its multi-second retry schedule and emitting a false crash warning.
        store
            .set_account_matrix_session(
                account.account_id,
                "MATRIXDEVICE",
                "matrix-access",
                "store-key",
            )
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_millis(250),
            persist_latest_with_retry(
                &restarted,
                &store,
                account.account_id,
                "store-key",
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("stale OAuth persistence should not retry");

        // The auth-aware logout path dispatches to OAuth revocation rather than
        // Matrix `/logout`. OAuth2 correctly rejects this test server's insecure
        // revocation URL; lifecycle intentionally logs and swallows that failure
        // after local teardown.
        let revocation_error = refreshing.logout().await.unwrap_err();
        assert!(revocation_error.to_string().contains("revocation"));

        sqlx_core::query::query("DELETE FROM matrix_oauth_registrations WHERE issuer_url = $1")
            .bind(&persisted.issuer_url)
            .execute(store.pool())
            .await
            .unwrap();
        store.delete_account_row(account.account_id).await.unwrap();
        server.abort();
    }
}
