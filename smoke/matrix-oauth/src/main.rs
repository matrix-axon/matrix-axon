//! Black-box ADR 0097 smoke and interoperability harness.
//!
//! The harness talks to the shipped `axon` binary only over `/v1/`. A pinned
//! matrix-rust-sdk client plays the independent trusted or fresh Matrix device.
//! Protocol secrets are retained in memory solely so the Axon log can be
//! checked for accidental disclosure; the harness emits only stable phase
//! names and creates no failure artifact.

use std::{
    fs::OpenOptions,
    future::{Future, IntoFuture},
    path::{Path, PathBuf},
    pin::Pin,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use matrix_sdk::{
    authentication::{
        matrix::MatrixSession,
        oauth::{
            qrcode::{GeneratedQrProgress, GrantLoginProgress, LoginProgress},
            registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
        },
        SessionTokens,
    },
    config::{RequestConfig, SyncSettings},
    ruma::{
        api::client::room::create_room::v3::Request as CreateRoomRequest,
        events::room::message::RoomMessageEventContent, serde::Raw, OwnedEventId, OwnedRoomId,
        OwnedUserId,
    },
    store::RoomLoadSettings,
    Client, SessionMeta,
};
use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const FLOW_TIMEOUT: Duration = Duration::from_secs(120);
const START_TIMEOUT: Duration = Duration::from_secs(120);
// Axon's sync-engine tracker has its own 30-second graceful drain budget.
// Leave room for the surrounding HTTP and process teardown before escalating.
const AXON_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(45);
const BODY_LIMIT: usize = 1024 * 1024;
const FLOW_POLL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct Config {
    mode: String,
    homeserver: String,
    mas_base: Url,
    database_url: String,
    matrix_password: String,
    user_id: OwnedUserId,
    trusted_device_id: String,
    run_dir: PathBuf,
    axon_bin: PathBuf,
    axon_port: u16,
    compose_file: PathBuf,
    compose_project: String,
}

impl Config {
    fn load() -> Result<Self> {
        let mode = std::env::args()
            .nth(1)
            .ok_or_else(|| anyhow!("missing lane name"))?;
        if !matches!(
            mode.as_str(),
            "api" | "acquire" | "grant" | "browser" | "unsupported"
        ) {
            bail!("unknown lane name");
        }
        let user_id = OwnedUserId::try_from(required("MATRIX_OAUTH_USER_ID")?)
            .map_err(|_| anyhow!("invalid MATRIX_OAUTH_USER_ID"))?;
        Ok(Self {
            mode,
            homeserver: required("MATRIX_OAUTH_HOMESERVER")?,
            mas_base: Url::parse(&required("MATRIX_OAUTH_MAS_BASE")?)
                .context("parse MATRIX_OAUTH_MAS_BASE")?,
            database_url: required("MATRIX_OAUTH_DATABASE_URL")?,
            matrix_password: required("MATRIX_OAUTH_MATRIX_PASSWORD")?,
            user_id,
            trusted_device_id: required("MATRIX_OAUTH_TRUSTED_DEVICE_ID")?,
            run_dir: PathBuf::from(required("MATRIX_OAUTH_HARNESS_RUN_DIR")?),
            axon_bin: PathBuf::from(required("AXON_SERVER_BIN")?),
            axon_port: required("MATRIX_OAUTH_AXON_PORT")?
                .parse()
                .map_err(|_| anyhow!("invalid MATRIX_OAUTH_AXON_PORT"))?,
            compose_file: PathBuf::from(required("MATRIX_OAUTH_COMPOSE_FILE")?),
            compose_project: required("MATRIX_OAUTH_COMPOSE_PROJECT")?,
        })
    }
}

fn required(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("missing required environment variable {name}"))
}

#[derive(Clone, Default)]
struct SecretTracker(Arc<Mutex<Vec<String>>>);

impl SecretTracker {
    fn remember(&self, value: impl Into<String>) {
        let value = value.into();
        if !value.is_empty() {
            self.0.lock().expect("secret tracker lock").push(value);
        }
    }

    fn assert_absent_from(&self, path: &Path) -> Result<()> {
        let log = std::fs::read_to_string(path).context("read Axon log for disclosure check")?;
        let lower = log.to_ascii_lowercase();
        for forbidden in FORBIDDEN_LOG_FIELDS {
            if lower.contains(forbidden) {
                bail!("Axon log contains secret-bearing field name {forbidden}");
            }
        }
        for secret in self.0.lock().expect("secret tracker lock").iter() {
            if secret.len() >= 6 && log.contains(secret) {
                bail!("Axon log contains runtime protocol material");
            }
        }
        Ok(())
    }
}

/// Field names that must never appear in Axon's log, or in anything copied out
/// of it.
const FORBIDDEN_LOG_FIELDS: [&str; 10] = [
    "qr_code_data",
    "check_code",
    "authorization_user_code",
    "user_code",
    "device_code",
    "verification_uri",
    "access_token",
    "refresh_token",
    "secrets_bundle",
    "recovery_key",
];

struct AxonProcess {
    config: Config,
    child: Option<Child>,
    log_path: PathBuf,
    store_key: String,
    bearer_token: String,
}

impl AxonProcess {
    fn prepare(config: Config, secrets: &SecretTracker) -> Result<Self> {
        std::fs::create_dir_all(&config.run_dir).context("create harness run directory")?;
        let log_path = config.run_dir.join("axon.log");
        let store_key = format!("matrix-oauth-smoke-{}", Uuid::new_v4());
        let bearer_token = issue_axon_token(&config, &store_key)?;
        secrets.remember(config.matrix_password.clone());
        secrets.remember(store_key.clone());
        secrets.remember(bearer_token.clone());

        Ok(Self {
            config,
            child: None,
            log_path,
            store_key,
            bearer_token,
        })
    }

    fn api(&self) -> Result<Api> {
        Api::new(
            format!("http://127.0.0.1:{}", self.config.axon_port),
            self.bearer_token.clone(),
            self.config.user_id.to_string(),
        )
    }

    async fn spawn(&mut self) -> Result<()> {
        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
            .context("open Axon log")?;
        let stderr = stdout.try_clone().context("clone Axon log handle")?;
        let mut command = Command::new(&self.config.axon_bin);
        apply_axon_env(&mut command, &self.config, &self.store_key);
        let child = command
            .current_dir(&self.config.run_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .context("spawn axon-server")?;
        let port = self.config.axon_port;
        self.child = Some(child);
        wait_for_health(
            port,
            self.child
                .as_mut()
                .expect("spawned Axon child remains owned"),
        )
        .await
    }

    async fn stop(&mut self) -> Result<()> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        if child.try_wait().context("inspect axon-server")?.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        unsafe {
            if libc::kill(child.id() as i32, libc::SIGTERM) != 0 {
                let signal_error = std::io::Error::last_os_error();
                if child
                    .try_wait()
                    .context("reinspect axon-server after signal failure")?
                    .is_some()
                {
                    return Ok(());
                }
                return Err(signal_error).context("signal axon-server");
            }
        }
        let deadline = tokio::time::Instant::now() + AXON_SHUTDOWN_TIMEOUT;
        loop {
            if child.try_wait().context("wait for axon-server")?.is_some() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                child.kill().context("kill unresponsive axon-server")?;
                let _ = child.wait();
                bail!("axon-server did not stop within its shutdown budget");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

impl Drop for AxonProcess {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn issue_axon_token(config: &Config, store_key: &str) -> Result<String> {
    let mut command = Command::new(&config.axon_bin);
    apply_axon_env(&mut command, config, store_key);
    let output = command
        .current_dir(&config.run_dir)
        .args(["token", "issue", "--label", "matrix-oauth-smoke"])
        .output()
        .context("run axon token issue")?;
    if !output.status.success() {
        bail!("axon token issue failed");
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .last()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("axon token issue returned no token"))
}

fn apply_axon_env(command: &mut Command, config: &Config, store_key: &str) {
    command
        // The harness needs these values for its independent SDK/MAS actors,
        // but the Axon subprocess must never inherit them.
        .env_remove("MATRIX_OAUTH_COMPATIBILITY_TOKEN")
        .env_remove("MATRIX_OAUTH_MATRIX_PASSWORD")
        .env("DATABASE_URL", &config.database_url)
        .env("AXON_SERVER__PORT", config.axon_port.to_string())
        .env("AXON_SYNC__STORE_KEY", store_key)
        .env("AXON_SYNC__DATA_DIR", config.run_dir.join("sync"))
        .env("AXON_SEARCH__INDEX_PATH", config.run_dir.join("search"))
        .env("AXON_MEDIA__CACHE_DIR", config.run_dir.join("media"))
        .env("AXON_MEDIA__UPLOADS_DIR", config.run_dir.join("uploads"))
        .env("AXON_SYNC__MATRIX_OAUTH__REQUEST_TIMEOUT_SECS", "15")
        .env(
            "RUST_LOG",
            "info,sqlx::query=error,matrix_sdk_crypto=error,matrix_sdk::encryption::backups=error,axon_sync=debug",
        );
}

fn ensure_axon_is_running(child: &mut Child) -> Result<()> {
    if let Some(status) = child
        .try_wait()
        .context("inspect axon-server during startup")?
    {
        bail!("axon-server exited before becoming healthy with {status}");
    }
    Ok(())
}

async fn wait_for_health(port: u16, child: &mut Child) -> Result<()> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .context("build health client")?;
    let url = format!("http://127.0.0.1:{port}/healthz");
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        ensure_axon_is_running(child)?;
        if http
            .get(&url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            return Ok(());
        }
        ensure_axon_is_running(child)?;
        if tokio::time::Instant::now() >= deadline {
            bail!("axon-server did not become healthy");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    base: String,
    token: String,
    expected_user_id: String,
}

impl Api {
    fn new(base: String, token: String, expected_user_id: String) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(HTTP_TIMEOUT)
                .build()
                .context("build Axon API client")?,
            base,
            token,
            expected_user_id,
        })
    }

    async fn raw(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        authenticated: bool,
    ) -> Result<(StatusCode, String)> {
        let mut request = self.http.request(method, format!("{}{}", self.base, path));
        if authenticated {
            request = request.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("Axon API request failed")?;
        let status = response.status();
        let bytes = bounded_body(
            response,
            "read Axon API response failed",
            "Axon API response exceeded the harness limit",
        )
        .await?;
        let text = String::from_utf8(bytes).context("Axon API response was not UTF-8")?;
        Ok((status, text))
    }

    async fn envelope<T: DeserializeOwned>(
        &self,
        operation: &'static str,
        method: Method,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> Result<T> {
        let (status, text) = self.raw(method, path, body, true).await?;
        if status != expected {
            bail!("Axon API {operation} returned HTTP {status}; expected {expected}");
        }
        decode_envelope(&text)
            .map_err(|_| anyhow!("Axon API {operation} returned an invalid success envelope"))
    }

    async fn create_acquire(&self) -> Result<AcquireFlow> {
        self.envelope(
            "acquisition creation",
            Method::POST,
            "/v1/accounts/login/qr",
            Some(json!({ "expected_user_id": self.expected_user_id.as_str(), "presentation": "scan" })),
            StatusCode::CREATED,
        )
        .await
    }

    async fn create_acquire_after_cancellation(&self) -> Result<AcquireFlow> {
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            let (status, text) = self
                .raw(
                    Method::POST,
                    "/v1/accounts/login/qr",
                    Some(json!({ "expected_user_id": self.expected_user_id.as_str(), "presentation": "scan" })),
                    true,
                )
                .await?;
            if status == StatusCode::CREATED {
                let envelope: Envelope<AcquireFlow> = serde_json::from_str(&text).map_err(|_| {
                    anyhow!(
                        "Axon API acquisition creation after cancellation returned an invalid success envelope"
                    )
                })?;
                return Ok(envelope.data);
            }
            if status != StatusCode::CONFLICT {
                bail!(
                    "Axon API acquisition creation after cancellation returned HTTP {status}; expected 201 Created or transient 409 Conflict"
                );
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("cancelled acquisition did not release its identity reservation in time");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn acquire(&self, flow_id: Uuid) -> Result<AcquireFlow> {
        self.envelope(
            "acquisition lookup",
            Method::GET,
            &format!("/v1/accounts/login/qr/{flow_id}"),
            None,
            StatusCode::OK,
        )
        .await
    }

    async fn acquire_scan(&self, flow_id: Uuid, qr_code_data: &str) -> Result<()> {
        let _: AcquireFlow = self
            .envelope(
                "acquisition scan submission",
                Method::POST,
                &format!("/v1/accounts/login/qr/{flow_id}/scan"),
                Some(json!({ "qr_code_data": qr_code_data })),
                StatusCode::OK,
            )
            .await?;
        Ok(())
    }

    async fn delete_acquire(&self, flow_id: Uuid) -> Result<()> {
        let (status, _) = self
            .raw(
                Method::DELETE,
                &format!("/v1/accounts/login/qr/{flow_id}"),
                None,
                true,
            )
            .await?;
        if status != StatusCode::NO_CONTENT {
            bail!(
                "Axon API acquisition cancellation returned HTTP {status}; expected 204 No Content"
            );
        }
        Ok(())
    }

    async fn create_grant(&self, account_id: Uuid, presentation: &str) -> Result<GrantFlow> {
        self.envelope(
            "grant creation",
            Method::POST,
            &format!("/v1/accounts/{account_id}/login-grants/qr"),
            Some(json!({ "presentation": presentation })),
            StatusCode::CREATED,
        )
        .await
    }

    async fn grant(&self, account_id: Uuid, flow_id: Uuid) -> Result<GrantFlow> {
        self.envelope(
            "grant lookup",
            Method::GET,
            &format!("/v1/accounts/{account_id}/login-grants/qr/{flow_id}"),
            None,
            StatusCode::OK,
        )
        .await
    }

    async fn grant_scan(&self, account_id: Uuid, flow_id: Uuid, qr_code_data: &str) -> Result<()> {
        let _: GrantFlow = self
            .envelope(
                "grant scan submission",
                Method::POST,
                &format!("/v1/accounts/{account_id}/login-grants/qr/{flow_id}/scan"),
                Some(json!({ "qr_code_data": qr_code_data })),
                StatusCode::OK,
            )
            .await?;
        Ok(())
    }

    async fn delete_grant(&self, account_id: Uuid, flow_id: Uuid) -> Result<()> {
        let (status, _) = self
            .raw(
                Method::DELETE,
                &format!("/v1/accounts/{account_id}/login-grants/qr/{flow_id}"),
                None,
                true,
            )
            .await?;
        if status != StatusCode::NO_CONTENT {
            bail!("Axon API grant cancellation returned HTTP {status}; expected 204 No Content");
        }
        Ok(())
    }

    /// Start a browser sign-in (ADR 0117). An earlier flow for the same user
    /// holds its reservation until its driver has cleaned up, so a `409` right
    /// after one ends is retried until that release.
    async fn create_browser(&self) -> Result<BrowserFlow> {
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        loop {
            let (status, text) = self
                .raw(
                    Method::POST,
                    "/v1/accounts/login/browser",
                    Some(json!({ "expected_user_id": self.expected_user_id.as_str() })),
                    true,
                )
                .await?;
            if status == StatusCode::CREATED {
                return decode_envelope(&text).map_err(|_| {
                    anyhow!(
                        "Axon API browser sign-in creation returned an invalid success envelope"
                    )
                });
            }
            if status != StatusCode::CONFLICT {
                bail!(
                    "Axon API browser sign-in creation returned HTTP {status}; expected 201 Created or transient 409 Conflict"
                );
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("browser sign-in creation kept returning 409 Conflict");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn browser(&self, flow_id: Uuid) -> Result<BrowserFlow> {
        self.envelope(
            "browser sign-in lookup",
            Method::GET,
            &format!("/v1/accounts/login/browser/{flow_id}"),
            None,
            StatusCode::OK,
        )
        .await
    }

    /// Import the account's secrets with its recovery key (ADR 0098).
    async fn recover(&self, account_id: Uuid, recovery_key: &str) -> Result<()> {
        let (status, _) = self
            .raw(
                Method::POST,
                &format!("/v1/accounts/{account_id}/recover"),
                Some(json!({ "recovery_key": recovery_key })),
                true,
            )
            .await?;
        if status != StatusCode::OK {
            bail!("Axon API recovery returned HTTP {status}; expected 200 OK");
        }
        Ok(())
    }

    async fn accounts(&self) -> Result<Vec<Account>> {
        self.envelope(
            "account listing",
            Method::GET,
            "/v1/accounts",
            None,
            StatusCode::OK,
        )
        .await
    }

    /// Ask Axon to retry every pending UTD now. Unlike the arrival stream, this
    /// path downloads each room's keys from the server-side backup first, so
    /// it separates "the key is obtainable but nothing asked for it" from "the
    /// key cannot be obtained".
    async fn redecrypt(&self, account_id: Uuid) -> Result<RedecryptProbe> {
        self.envelope(
            "re-decryption probe",
            Method::POST,
            &format!("/v1/accounts/{account_id}/utds/redecrypt"),
            None,
            StatusCode::OK,
        )
        .await
    }

    async fn timeline(&self, account_id: Uuid, room_id: &str) -> TimelinePoll {
        let encoded: String = url::form_urlencoded::byte_serialize(room_id.as_bytes()).collect();
        let response = self
            .raw(
                Method::GET,
                &format!("/v1/accounts/{account_id}/rooms/{encoded}/timeline?limit=20"),
                None,
                true,
            )
            .await;
        match response {
            Err(_) => TimelinePoll::RequestFailed,
            Ok((status, _)) if status != StatusCode::OK => TimelinePoll::HttpStatus(status),
            Ok((_, text)) => match decode_envelope(&text) {
                Ok(timeline) => TimelinePoll::Timeline(timeline),
                Err(_) => TimelinePoll::InvalidResponse,
            },
        }
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

fn decode_envelope<T: DeserializeOwned>(text: &str) -> serde_json::Result<T> {
    serde_json::from_str::<Envelope<T>>(text).map(|envelope| envelope.data)
}

#[derive(Clone, Deserialize)]
struct AcquireFlow {
    flow_id: Uuid,
    stage: String,
    account_id: Option<Uuid>,
    qr_code_data: Option<String>,
    check_code: Option<String>,
    authorization_user_code: Option<String>,
    verification_uri: Option<String>,
    error_code: Option<String>,
}

#[derive(Clone, Deserialize)]
struct GrantFlow {
    flow_id: Uuid,
    account_id: Uuid,
    stage: String,
    qr_code_data: Option<String>,
    check_code: Option<String>,
    verification_uri: Option<String>,
    error_code: Option<String>,
}

#[derive(Clone, Deserialize)]
struct BrowserFlow {
    flow_id: Uuid,
    stage: String,
    account_id: Option<Uuid>,
    verification_uri: Option<String>,
    user_code: Option<String>,
    error_code: Option<String>,
}

trait FlowState {
    fn stage(&self) -> &str;
    /// The flow's terminal `error_code`, if it failed. Naming it in the bail
    /// below is the difference between "something went wrong" and a diagnosis:
    /// the run directory holding Axon's log is deleted when the lane exits.
    fn error_code(&self) -> Option<&str>;
}

impl FlowState for AcquireFlow {
    fn stage(&self) -> &str {
        &self.stage
    }

    fn error_code(&self) -> Option<&str> {
        self.error_code.as_deref()
    }
}

impl FlowState for GrantFlow {
    fn stage(&self) -> &str {
        &self.stage
    }

    fn error_code(&self) -> Option<&str> {
        self.error_code.as_deref()
    }
}

impl FlowState for BrowserFlow {
    fn stage(&self) -> &str {
        &self.stage
    }

    fn error_code(&self) -> Option<&str> {
        self.error_code.as_deref()
    }
}

/// Counters only: nothing in this response can carry secrets or event content.
#[derive(Deserialize)]
struct RedecryptProbe {
    selected: usize,
    attempted: usize,
    decrypted: usize,
    still_pending: usize,
    timed_out: bool,
}

#[derive(Deserialize)]
struct Account {
    account_id: Uuid,
    user_id: String,
    state: String,
    // Nullable on the wire for forward compatibility, though Axon currently
    // always sends it.
    verified: Option<bool>,
    session_rejected_at: Option<String>,
}

#[derive(Deserialize)]
struct Timeline {
    events: Vec<TimelineEvent>,
}

#[derive(Deserialize)]
struct TimelineEvent {
    event_id: String,
    #[serde(rename = "type")]
    event_type: String,
    redacted: bool,
    body: Option<String>,
}

enum TimelinePoll {
    RequestFailed,
    HttpStatus(StatusCode),
    InvalidResponse,
    Timeline(Timeline),
}

/// Only these classifications reach diagnostics, never response text or event data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryObservation {
    RequestFailed,
    HttpStatus(u16),
    InvalidResponse,
    MissingEvent,
    EncryptedEvent,
    RedactedEvent,
    UnexpectedEventType,
    BodyMismatch,
    Decrypted,
}

impl std::fmt::Display for HistoryObservation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestFailed => f.write_str("request_failed"),
            Self::HttpStatus(status) => write!(f, "http_{status}"),
            Self::InvalidResponse => f.write_str("invalid_response"),
            Self::MissingEvent => f.write_str("missing_event"),
            Self::EncryptedEvent => f.write_str("encrypted_event"),
            Self::RedactedEvent => f.write_str("redacted_event"),
            Self::UnexpectedEventType => f.write_str("unexpected_event_type"),
            Self::BodyMismatch => f.write_str("body_mismatch"),
            Self::Decrypted => f.write_str("decrypted"),
        }
    }
}

fn observe_history(poll: TimelinePoll, event_id: &str, marker: &str) -> HistoryObservation {
    match poll {
        TimelinePoll::RequestFailed => HistoryObservation::RequestFailed,
        TimelinePoll::HttpStatus(status) => HistoryObservation::HttpStatus(status.as_u16()),
        TimelinePoll::InvalidResponse => HistoryObservation::InvalidResponse,
        TimelinePoll::Timeline(timeline) => {
            let Some(event) = timeline
                .events
                .iter()
                .find(|event| event.event_id == event_id)
            else {
                return HistoryObservation::MissingEvent;
            };
            if event.redacted {
                HistoryObservation::RedactedEvent
            } else if event.event_type == "m.room.encrypted" {
                HistoryObservation::EncryptedEvent
            } else if event.event_type != "m.room.message" {
                HistoryObservation::UnexpectedEventType
            } else if event.body.as_deref() != Some(marker) {
                HistoryObservation::BodyMismatch
            } else {
                HistoryObservation::Decrypted
            }
        }
    }
}

struct SeededPeer {
    client: Client,
    room_id: OwnedRoomId,
    history_event_id: OwnedEventId,
    history_marker: String,
    /// Held only for the browser lane's recovery step, and tracked as a
    /// secret for the disclosure check.
    recovery_key: String,
}

#[derive(Deserialize)]
struct TrustedLogin {
    access_token: String,
    user_id: String,
    device_id: String,
}

async fn trusted_session(config: &Config, secrets: &SecretTracker) -> Result<MatrixSession> {
    // Synapse's delegated-auth listener does not serve password login. MAS's
    // compatibility endpoint holds the user sync lock and commits the session
    // before upserting the Synapse device. Its issue-compatibility-token CLI
    // reverses that order, allowing provisioning to delete the new device.
    let http = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| anyhow!("build trusted-device login client failed"))?;
    let url = config
        .mas_base
        .join("_matrix/client/v3/login")
        .map_err(|_| anyhow!("build trusted-device login endpoint failed"))?;
    let response = http
        .post(url)
        .json(&json!({
            "type": "m.login.password",
            "identifier": { "type": "m.id.user", "user": config.user_id.as_str() },
            "password": config.matrix_password,
            "device_id": config.trusted_device_id,
        }))
        .send()
        .await
        .map_err(|_| anyhow!("trusted-device password login request failed"))?;
    if response.status() != StatusCode::OK {
        bail!(
            "trusted-device password login returned HTTP {}",
            response.status().as_u16()
        );
    }
    let body = bounded_body(
        response,
        "read trusted-device login response failed",
        "trusted-device login response exceeded the harness limit",
    )
    .await?;
    let login: TrustedLogin = serde_json::from_slice(&body)
        .map_err(|_| anyhow!("trusted-device login returned an invalid response"))?;
    secrets.remember(login.access_token.clone());
    if login.user_id != config.user_id.as_str()
        || login.device_id != config.trusted_device_id
        || login.access_token.is_empty()
    {
        bail!("trusted-device login returned an unexpected identity or empty token");
    }
    Ok(MatrixSession {
        meta: SessionMeta {
            user_id: config.user_id.clone(),
            device_id: login.device_id.as_str().into(),
        },
        tokens: SessionTokens {
            access_token: login.access_token,
            refresh_token: None,
        },
    })
}

async fn seed_trusted_peer(config: &Config, secrets: &SecretTracker) -> Result<SeededPeer> {
    let store = config.run_dir.join("trusted-sdk");
    tokio::fs::create_dir_all(&store)
        .await
        .context("create trusted SDK store")?;
    let client = Client::builder()
        .homeserver_url(&config.homeserver)
        .request_config(RequestConfig::new().timeout(HTTP_TIMEOUT))
        .sqlite_store(&store, Some("trusted-sdk-store-key"))
        .build()
        .await
        .map_err(|_| anyhow!("build trusted SDK client failed"))?;
    let session = trusted_session(config, secrets).await?;
    client
        .matrix_auth()
        .restore_session(session, RoomLoadSettings::default())
        .await
        .map_err(|_| anyhow!("restore trusted SDK session failed"))?;
    client
        .sync_once(SyncSettings::default())
        .await
        .map_err(|_| anyhow!("initial trusted-device sync failed"))?;
    client
        .encryption()
        .bootstrap_cross_signing(None)
        .await
        .map_err(|_| anyhow!("cross-signing bootstrap failed"))?;
    client
        .sync_once(SyncSettings::default())
        .await
        .map_err(|_| anyhow!("post-bootstrap sync failed"))?;
    let trusted = client
        .encryption()
        .get_own_device()
        .await
        .map_err(|_| anyhow!("trusted-device lookup failed"))?
        .is_some_and(|device| device.is_cross_signed_by_owner());
    if !trusted {
        bail!("seed device is not cross-signed");
    }

    let mut request = CreateRoomRequest::new();
    request.name = Some("Matrix OAuth interoperability".to_owned());
    let room = client
        .create_room(request)
        .await
        .map_err(|_| anyhow!("encrypted-room creation failed"))?;
    room.enable_encryption()
        .await
        .map_err(|_| anyhow!("room encryption enable failed"))?;
    client
        .sync_once(SyncSettings::default())
        .await
        .map_err(|_| anyhow!("encrypted-room sync failed"))?;
    let history_marker = format!("matrix-oauth-history-{}", Uuid::new_v4());
    let history_event = room
        .send(RoomMessageEventContent::text_plain(&history_marker))
        .await
        .map_err(|_| anyhow!("encrypted history send failed"))?;
    let recovery_key = tokio::time::timeout(
        FLOW_TIMEOUT,
        client
            .encryption()
            .recovery()
            .enable()
            .wait_for_backups_to_upload(),
    )
    .await
    .map_err(|_| anyhow!("secure-backup upload timed out"))?
    .map_err(|_| anyhow!("secure-backup enable failed"))?;
    if recovery_key.is_empty() {
        bail!("secure-backup enable returned no recovery key");
    }
    secrets.remember(recovery_key.clone());
    Ok(SeededPeer {
        client,
        room_id: room.room_id().to_owned(),
        history_event_id: history_event.response.event_id,
        history_marker,
        recovery_key,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Approval {
    Consent,
    Reject,
}

struct MasApprover {
    base: Url,
    username: String,
    password: String,
}

impl MasApprover {
    async fn act(&self, verification_uri: &str, action: Approval) -> Result<()> {
        let uri =
            Url::parse(verification_uri).map_err(|_| anyhow!("invalid MAS verification URI"))?;
        if uri.scheme() != self.base.scheme()
            || uri.host_str() != self.base.host_str()
            || uri.port_or_known_default() != self.base.port_or_known_default()
        {
            bail!("verification URI did not target the test authorization server");
        }
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .redirect(reqwest::redirect::Policy::limited(8))
            .timeout(HTTP_TIMEOUT)
            .build()
            .context("build MAS approval client")?;
        let response = client
            .get(uri)
            .send()
            .await
            .map_err(|_| anyhow!("open MAS approval failed"))?;
        let (mut page_url, mut page) = bounded_html(response).await?;
        if page.contains("name=\"username\"") {
            let csrf = extract_csrf(&page)?;
            let response = client
                .post(page_url.clone())
                .form(&[
                    ("csrf", csrf.as_str()),
                    ("username", self.username.as_str()),
                    ("password", self.password.as_str()),
                ])
                .send()
                .await
                .map_err(|_| anyhow!("MAS password login failed"))?;
            (page_url, page) = bounded_html(response).await?;
        }
        if !page.contains("name=\"action\"") {
            bail!("MAS did not render the device approval form");
        }
        let csrf = extract_csrf(&page)?;
        let mut fields = vec![
            ("csrf", csrf.as_str()),
            (
                "action",
                if action == Approval::Consent {
                    "consent"
                } else {
                    "reject"
                },
            ),
        ];
        if action == Approval::Consent {
            if !page.contains("name=\"confirm_device\"") {
                bail!("MAS approval form omitted explicit device confirmation");
            }
            fields.push(("confirm_device", "on"));
        }
        let response = client
            .post(page_url)
            .form(&fields)
            .send()
            .await
            .map_err(|_| anyhow!("submit MAS approval failed"))?;
        let (_, page) = bounded_html(response).await?;
        assert_mas_decision(&page, action)?;
        Ok(())
    }
}

fn assert_mas_decision(page: &str, action: Approval) -> Result<()> {
    let outcome_element = match action {
        Approval::Consent => "<div class=\"icon success\">",
        Approval::Reject => "<div class=\"icon invalid\">",
    };
    if !page.contains(outcome_element) || page.contains("name=\"action\"") {
        bail!("MAS did not confirm the requested approval decision");
    }
    Ok(())
}

async fn bounded_html(response: reqwest::Response) -> Result<(Url, String)> {
    if !response.status().is_success() {
        bail!("MAS returned an unexpected status");
    }
    let url = response.url().clone();
    let bytes = bounded_body(
        response,
        "read MAS page failed",
        "MAS page exceeded the harness limit",
    )
    .await?;
    let body = String::from_utf8(bytes).map_err(|_| anyhow!("MAS page was not UTF-8"))?;
    Ok((url, body))
}

async fn bounded_body(
    mut response: reqwest::Response,
    read_error: &'static str,
    limit_error: &'static str,
) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > BODY_LIMIT as u64)
    {
        bail!("{limit_error}");
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!(read_error))? {
        if chunk.len() > BODY_LIMIT.saturating_sub(body.len()) {
            bail!("{limit_error}");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn extract_csrf(page: &str) -> Result<String> {
    page.split("name=\"csrf\" value=\"")
        .nth(1)
        .and_then(|tail| tail.split('"').next())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("MAS form omitted its CSRF field"))
}

fn client_metadata() -> Raw<ClientMetadata> {
    let client_uri = Localized::new(
        Url::parse("https://github.com/matrix-axon/matrix-axon")
            .expect("static client URI is valid"),
        [],
    );
    Raw::new(&ClientMetadata {
        client_name: Some(Localized::new("Axon interoperability SDK".to_owned(), [])),
        ..ClientMetadata::new(
            ApplicationType::Native,
            vec![OAuthGrantType::DeviceCode],
            client_uri,
        )
    })
    .expect("static client metadata serializes")
}

async fn drive_peer_grant(
    peer: &Client,
    api: &Api,
    flow_id: Uuid,
    approver: &MasApprover,
    secrets: &SecretTracker,
    approval: Approval,
) -> Result<()> {
    let oauth = peer.oauth();
    let grant = oauth.grant_login_with_qr_code().generate();
    let mut progress = Box::pin(grant.subscribe_to_progress());
    let mut future = grant.into_future();
    let mut progress_ended = false;
    // Everything the harness does once the grant is waiting for authorization,
    // driven by this `select!` rather than run inline in the progress arm. The
    // SDK sends `m.login.protocol_accepted` only on the poll that follows
    // `confirm()`, and the new device cannot reach `waiting_for_authorization`
    // until that message arrives -- so waiting for the stage inline would
    // starve the one future that can deliver it, and Axon would sit on the
    // rendezvous channel until it expired. The earlier stage waits are inline
    // because nothing they wait on depends on the grant future being polled.
    let mut authorizing: Pin<Box<dyn Future<Output = Result<()>> + '_>> =
        Box::pin(std::future::pending());
    let deadline = tokio::time::Instant::now() + FLOW_TIMEOUT;
    loop {
        tokio::select! {
            result = &mut future => {
                return match (approval, result.is_ok()) {
                    (Approval::Consent, true) | (Approval::Reject, false) => Ok(()),
                    (Approval::Consent, false) => Err(anyhow!("trusted SDK grant failed")),
                    (Approval::Reject, true) => Err(anyhow!("rejected authorization unexpectedly completed")),
                };
            }
            result = &mut authorizing => {
                result?;
                authorizing = Box::pin(std::future::pending());
            }
            update = progress.next(), if !progress_ended => match update {
                Some(GrantLoginProgress::Starting | GrantLoginProgress::SyncingSecrets) => {}
                Some(GrantLoginProgress::EstablishingSecureChannel(GeneratedQrProgress::QrReady(qr))) => {
                    let encoded = qr.to_base64();
                    secrets.remember(encoded.clone());
                    api.acquire_scan(flow_id, &encoded).await?;
                }
                Some(GrantLoginProgress::EstablishingSecureChannel(GeneratedQrProgress::QrScanned(sender))) => {
                    let state = wait_acquire_stage(api, flow_id, "check_code_to_display", FLOW_TIMEOUT).await?;
                    let code = parse_check_code(state.check_code.as_deref())?;
                    tokio::time::timeout(HTTP_TIMEOUT, sender.send(code))
                        .await
                        .map_err(|_| anyhow!("trusted-device check-code submission timed out"))?
                        .map_err(|_| anyhow!("submit trusted-device check code failed"))?;
                }
                Some(GrantLoginProgress::WaitingForAuth { verification_uri, continuation_sender }) => {
                    // 0.19 parks the grant here until the app confirms it is ready to
                    // proceed; 0.18 went on by itself. Confirming is what releases
                    // `m.login.protocol_accepted`, so it happens immediately -- the rest
                    // is handed to the `authorizing` branch above, which is polled
                    // alongside the grant future.
                    tokio::time::timeout(HTTP_TIMEOUT, continuation_sender.confirm())
                        .await
                        .map_err(|_| anyhow!("trusted-device continuation confirmation timed out"))?
                        .map_err(|_| anyhow!("confirm trusted-device continuation failed"))?;
                    authorizing = Box::pin(async move {
                        let state = wait_acquire_stage(api, flow_id, "waiting_for_authorization", FLOW_TIMEOUT).await?;
                        let user_code = state.authorization_user_code.ok_or_else(|| anyhow!("acquire flow omitted its authorization user code"))?;
                        secrets.remember(user_code);
                        let uri = verification_uri.to_string();
                        secrets.remember(uri.clone());
                        assert_waits_for_approval(|| api.acquire(flow_id), "acquire").await?;
                        approver.act(&uri, approval).await
                    });
                }
                Some(GrantLoginProgress::Done) | None => progress_ended = true,
            },
            _ = tokio::time::sleep_until(deadline) => bail!("trusted SDK grant timed out"),
        }
    }
}

async fn drive_fresh_login(
    fresh: &Client,
    api: &Api,
    account_id: Uuid,
    flow_id: Uuid,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    let registration = client_metadata().into();
    let oauth = fresh.oauth();
    let login = oauth.login_with_qr_code(Some(&registration)).generate();
    let mut progress = Box::pin(login.subscribe_to_progress());
    let mut future = login.into_future();
    let mut progress_ended = false;
    let deadline = tokio::time::Instant::now() + FLOW_TIMEOUT;
    loop {
        tokio::select! {
            result = &mut future => {
                return result.map_err(|_| anyhow!("fresh SDK QR login failed"));
            }
            update = progress.next(), if !progress_ended => match update {
                Some(LoginProgress::Starting | LoginProgress::SyncingSecrets) => {}
                Some(LoginProgress::EstablishingSecureChannel(GeneratedQrProgress::QrReady(qr))) => {
                    let encoded = qr.to_base64();
                    secrets.remember(encoded.clone());
                    api.grant_scan(account_id, flow_id, &encoded).await?;
                }
                Some(LoginProgress::EstablishingSecureChannel(GeneratedQrProgress::QrScanned(sender))) => {
                    let state = wait_grant_stage(api, account_id, flow_id, "check_code_to_display", FLOW_TIMEOUT).await?;
                    let code = parse_check_code(state.check_code.as_deref())?;
                    tokio::time::timeout(HTTP_TIMEOUT, sender.send(code))
                        .await
                        .map_err(|_| anyhow!("fresh-device check-code submission timed out"))?
                        .map_err(|_| anyhow!("submit fresh-device check code failed"))?;
                }
                Some(LoginProgress::WaitingForToken { user_code }) => {
                    secrets.remember(user_code);
                    let state = wait_grant_stage(api, account_id, flow_id, "waiting_for_authorization", FLOW_TIMEOUT).await?;
                    let uri = state.verification_uri.ok_or_else(|| anyhow!("grant flow omitted its authorization URI"))?;
                    secrets.remember(uri.clone());
                    assert_waits_for_approval(|| api.grant(account_id, flow_id), "grant").await?;
                    approver.act(&uri, Approval::Consent).await?;
                }
                Some(LoginProgress::Done) | None => progress_ended = true,
            },
            _ = tokio::time::sleep_until(deadline) => bail!("fresh SDK QR login timed out"),
        }
    }
}

fn parse_check_code(value: Option<&str>) -> Result<u8> {
    value
        .ok_or_else(|| anyhow!("flow omitted its check code"))?
        .parse()
        .map_err(|_| anyhow!("flow returned an invalid check code"))
}

async fn assert_waits_for_approval<T, F, Fut>(mut fetch: F, flow: &'static str) -> Result<()>
where
    T: FlowState,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    tokio::time::sleep(Duration::from_secs(2)).await;
    if fetch().await?.stage() != "waiting_for_authorization" {
        bail!("{flow} flow completed without explicit authorization-server approval");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum FlowWait<'a> {
    Stage(&'a str),
    Terminal,
}

fn is_terminal(stage: &str) -> bool {
    matches!(stage, "failed" | "cancelled" | "done")
}

async fn wait_for_flow<T, F, Fut>(
    mut fetch: F,
    target: FlowWait<'_>,
    timeout: Duration,
    flow: &'static str,
) -> Result<T>
where
    T: FlowState,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let state = fetch().await?;
        let terminal = is_terminal(state.stage());
        match target {
            FlowWait::Stage(wanted) if state.stage() == wanted => return Ok(state),
            FlowWait::Terminal if terminal => return Ok(state),
            FlowWait::Stage(_) if terminal => {
                bail!(
                    "{flow} flow reached an unexpected terminal stage: {} ({}), while waiting for {}",
                    state.stage(),
                    state.error_code().unwrap_or("no_error_code"),
                    match target {
                        FlowWait::Stage(wanted) => wanted,
                        FlowWait::Terminal => "terminal",
                    }
                );
            }
            FlowWait::Stage(_) | FlowWait::Terminal => {}
        }
        if tokio::time::Instant::now() >= deadline {
            let target_name = match target {
                FlowWait::Stage(_) => "stage",
                FlowWait::Terminal => "terminal",
            };
            bail!("{flow} {target_name} wait timed out");
        }
        tokio::time::sleep(FLOW_POLL_INTERVAL).await;
    }
}

async fn wait_acquire_stage(
    api: &Api,
    flow_id: Uuid,
    wanted: &str,
    timeout: Duration,
) -> Result<AcquireFlow> {
    wait_for_flow(
        || api.acquire(flow_id),
        FlowWait::Stage(wanted),
        timeout,
        "acquire",
    )
    .await
}

async fn wait_grant_stage(
    api: &Api,
    account_id: Uuid,
    flow_id: Uuid,
    wanted: &str,
    timeout: Duration,
) -> Result<GrantFlow> {
    wait_for_flow(
        || api.grant(account_id, flow_id),
        FlowWait::Stage(wanted),
        timeout,
        "grant",
    )
    .await
}

async fn wait_acquire_terminal(api: &Api, flow_id: Uuid) -> Result<AcquireFlow> {
    wait_for_flow(
        || api.acquire(flow_id),
        FlowWait::Terminal,
        FLOW_TIMEOUT,
        "acquire",
    )
    .await
}

async fn wait_grant_terminal(
    api: &Api,
    account_id: Uuid,
    flow_id: Uuid,
    timeout: Duration,
) -> Result<GrantFlow> {
    wait_for_flow(
        || api.grant(account_id, flow_id),
        FlowWait::Terminal,
        timeout,
        "grant",
    )
    .await
}

async fn acquire_axon(
    api: &Api,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<Uuid> {
    let flow = api.create_acquire().await?;
    drive_peer_grant(
        &peer.client,
        api,
        flow.flow_id,
        approver,
        secrets,
        Approval::Consent,
    )
    .await?;
    let terminal = wait_acquire_terminal(api, flow.flow_id).await?;
    if terminal.stage != "done" || terminal.error_code.is_some() {
        bail!(
            "Axon acquisition ended in {} ({})",
            terminal.stage,
            terminal.error_code.as_deref().unwrap_or("no_error_code")
        );
    }
    if terminal.qr_code_data.is_some()
        || terminal.check_code.is_some()
        || terminal.authorization_user_code.is_some()
        || terminal.verification_uri.is_some()
    {
        bail!("acquire terminal state retained stage-specific protocol material");
    }
    terminal
        .account_id
        .ok_or_else(|| anyhow!("completed acquisition omitted account id"))
}

async fn wait_account_ready(api: &Api, account_id: Uuid) -> Result<()> {
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        if api.accounts().await?.iter().any(|account| {
            account.account_id == account_id
                && account.user_id == api.expected_user_id.as_str()
                && account.state == "active"
                && account.verified == Some(true)
        }) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("acquired account did not become active and verified");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn wait_axon_decrypts(api: &Api, account_id: Uuid, peer: &SeededPeer) -> Result<()> {
    wait_axon_shows_decrypted(
        api,
        account_id,
        peer,
        peer.history_event_id.as_str(),
        &peer.history_marker,
        "pre-login encrypted history",
    )
    .await
}

async fn wait_axon_shows_decrypted(
    api: &Api,
    account_id: Uuid,
    peer: &SeededPeer,
    event_id: &str,
    marker: &str,
    what: &str,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + START_TIMEOUT;
    let mut last = None;
    let mut polls = 0;
    let mut api_failures = 0;
    let mut event_seen = false;
    let mut encrypted_seen = false;
    loop {
        let observation = observe_history(
            api.timeline(account_id, peer.room_id.as_str()).await,
            event_id,
            marker,
        );
        polls += 1;
        match observation {
            HistoryObservation::RequestFailed
            | HistoryObservation::HttpStatus(_)
            | HistoryObservation::InvalidResponse => api_failures += 1,
            HistoryObservation::MissingEvent => {}
            _ => event_seen = true,
        }
        encrypted_seen |= observation == HistoryObservation::EncryptedEvent;
        if last != Some(observation) {
            eprintln!("matrix-oauth: {what} observation {observation}");
            last = Some(observation);
        }
        if observation == HistoryObservation::Decrypted {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("Axon did not decrypt the {what} (polls={polls}, api_failures={api_failures}, event_seen={event_seen}, encrypted_seen={encrypted_seen}, last={observation})");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// How many redacted log lines a stall report may print.
const STALL_LOG_LINES: usize = 25;

/// Numeric fields a diagnostic log line may keep. Every other field is dropped:
/// values such as `error`, `room_id` and `event_id` can carry SDK text or ids.
const STALL_LOG_NUMERIC_FIELDS: [&str; 7] = [
    "count",
    "selected",
    "attempted",
    "decrypted",
    "still_pending",
    "startup_marked",
    "polls",
];

/// Reduce one Axon log line to `<time> <LEVEL> <target> <message> [n=<digits>…]`,
/// or `None` when the line is not one the stall report is allowed to show.
///
/// Allowlisted by target (`axon_sync::redecrypt`, `axon_sync::backup`, and the
/// SDK's `matrix_sdk::encryption::backups`, which the harness logs at `error`
/// only) or by severity (`WARN`/`ERROR` from any `axon_sync` target). The message is the text
/// before the first `key=value` token; field values never survive, apart from
/// the numeric counters above. A line naming a secret-bearing field, or
/// containing a tracked secret, is dropped whole.
fn redact_stall_log_line(line: &str, secrets: &[String]) -> Option<String> {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // Skip a CSI colour sequence: ESC [ ... final byte.
            if chars.peek() == Some(&'[') {
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            plain.push(ch);
        }
    }
    let lower = plain.to_ascii_lowercase();
    if FORBIDDEN_LOG_FIELDS
        .iter()
        .any(|forbidden| lower.contains(forbidden))
        || secrets
            .iter()
            .any(|secret| secret.len() >= 6 && plain.contains(secret.as_str()))
    {
        return None;
    }

    let tokens: Vec<&str> = plain.split_whitespace().collect();
    let target_at = tokens.iter().position(|token| {
        let target = token.trim_end_matches(':');
        target.split("::").next() == Some("axon_sync")
            || target.starts_with("matrix_sdk::encryption::backups")
    })?;
    let target = tokens[target_at].trim_end_matches(':');
    let level = tokens[..target_at]
        .iter()
        .rev()
        .find(|token| matches!(**token, "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR"))?;
    let severe = matches!(*level, "WARN" | "ERROR");
    let by_target = target.starts_with("axon_sync::redecrypt")
        || target.starts_with("axon_sync::backup")
        || target.starts_with("matrix_sdk::encryption::backups");
    let in_axon_sync = target.split("::").next() == Some("axon_sync");
    // The one INFO line outside those targets the report needs: the startup
    // sweep summary, whose counters show the pre-probe state.
    let startup_sweep = target.starts_with("axon_sync::engine")
        && plain.contains("startup UTD re-decryption sweep completed");
    if !(by_target || startup_sweep || severe && in_axon_sync) {
        return None;
    }

    let mut message = Vec::new();
    let mut counters = Vec::new();
    // Message words come only before the first `key=value` token. After it,
    // everything (including the words of a quoted value) is field content.
    let mut in_fields = false;
    let mut message_done = false;
    for token in &tokens[target_at + 1..] {
        if let Some((key, value)) = token.split_once('=') {
            in_fields = true;
            if STALL_LOG_NUMERIC_FIELDS.contains(&key)
                && !value.is_empty()
                && value.chars().all(|c| c.is_ascii_digit())
            {
                counters.push(format!("{key}={value}"));
            }
        } else if !in_fields && !message_done && message.len() < 12 {
            // A dropped word is marked, so `retrying 3 times` cannot read as
            // `retrying times`.
            message.push(if is_plain_message_word(token) {
                *token
            } else {
                "…"
            });
            // A word ending in `:` introduces interpolated error text.
            message_done = token.ends_with(':');
        }
    }
    if message.iter().all(|word| *word == "…") {
        return None;
    }
    // `HH:MM:SS` from a leading RFC 3339 timestamp, so events can be ordered
    // against the harness's own timestamps.
    let clock = tokens
        .first()
        .and_then(|token| token.split('T').nth(1))
        .map(|time| time.chars().take(8).collect::<String>())
        .filter(|time| time.len() == 8)
        .unwrap_or_else(|| "--:--:--".to_owned());
    let mut out = format!("{clock} {level} {target} {}", message.join(" "));
    if !counters.is_empty() {
        out.push(' ');
        out.push_str(&counters.join(" "));
    }
    // Cut on a char boundary: `String::truncate` panics inside a multi-byte char.
    Some(out.chars().take(200).collect())
}

/// A message word that cannot be an id or interpolated SDK text: ASCII
/// letters, `_` and `-`, with optional trailing punctuation. Anything
/// with a sigil (`!`, `$`, `@`, `#`), digits, a path or a quote is dropped.
fn is_plain_message_word(token: &str) -> bool {
    let word = token.trim_end_matches([',', '.', ':', ';']);
    !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'-')
}

/// Upper bound on the explicit re-decryption probe, so a hung key-backup
/// download cannot hold the report (and the original error) until the job
/// timeout.
const STALL_PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Most of the Axon log the report will scan, taken from its end.
const STALL_LOG_TAIL_BYTES: usize = 1 << 20;

/// Print what is safe to say about why Axon never decrypted the pre-login
/// history. The run directory holding Axon's log is deleted when the lane
/// exits and uploads no artifacts, so this is the only record of the stall.
///
/// Two observations, both free of event content and secrets:
/// 1. the counters from an explicit re-decryption (which fetches the room
///    keys from backup first), and the history state after it; and
/// 2. a short allowlisted tail of Axon's own re-decryption and backup lines.
async fn report_decrypt_stall(
    api: &Api,
    account_id: Uuid,
    peer: &SeededPeer,
    log_path: &Path,
    secrets: &SecretTracker,
) {
    // The probe repairs a stall it can fix, so everything observed after it
    // (the history read, the log tail) describes the post-probe state, not the
    // state at timeout; the output labels it accordingly.
    let probe = tokio::time::timeout(STALL_PROBE_TIMEOUT, api.redecrypt(account_id))
        .await
        .unwrap_or_else(|_| Err(anyhow!("timed out after {STALL_PROBE_TIMEOUT:?}")));
    match probe {
        Ok(probe) => eprintln!(
            "matrix-oauth: diag: explicit re-decryption selected={} attempted={} decrypted={} still_pending={} timed_out={}",
            probe.selected, probe.attempted, probe.decrypted, probe.still_pending, probe.timed_out
        ),
        Err(error) => eprintln!("matrix-oauth: diag: explicit re-decryption failed: {error}"),
    }
    // The back-fill is written before the sweep returns, but allow the timeline
    // read a moment to settle rather than reporting a stale read.
    let mut after = HistoryObservation::RequestFailed;
    for attempt in 0..5 {
        after = observe_history(
            api.timeline(account_id, peer.room_id.as_str()).await,
            peer.history_event_id.as_str(),
            &peer.history_marker,
        );
        if after == HistoryObservation::Decrypted {
            break;
        }
        if attempt < 4 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    eprintln!("matrix-oauth: diag: history after explicit re-decryption {after}");

    let tracked = secrets.0.lock().expect("secret tracker lock").clone();
    let Ok(bytes) = tokio::fs::read(log_path).await else {
        eprintln!("matrix-oauth: diag: Axon log unreadable");
        return;
    };
    // Lossy, so one invalid byte costs a line rather than the whole tail; a
    // partial first line after the cut fails the allowlist and is dropped.
    let tail = &bytes[bytes.len().saturating_sub(STALL_LOG_TAIL_BYTES)..];
    let log = String::from_utf8_lossy(tail);
    let mut kept: Vec<String> = log
        .lines()
        .filter_map(|line| redact_stall_log_line(line, &tracked))
        .collect();
    let dropped = kept.len().saturating_sub(STALL_LOG_LINES);
    kept.drain(..dropped);
    eprintln!(
        "matrix-oauth: diag: {} allowlisted Axon log line(s) shown, {} earlier omitted",
        kept.len(),
        dropped
    );
    for line in kept {
        eprintln!("matrix-oauth: diag: log {line}");
    }
}

async fn wait_axon_decrypts_or_report(
    process: &AxonProcess,
    api: &Api,
    account_id: Uuid,
    peer: &SeededPeer,
    secrets: &SecretTracker,
) -> Result<()> {
    let result = wait_axon_decrypts(api, account_id, peer).await;
    if result.is_err() {
        report_decrypt_stall(api, account_id, peer, &process.log_path, secrets).await;
    }
    result
}

async fn fresh_client(config: &Config) -> Result<Client> {
    let store = config.run_dir.join(format!("fresh-sdk-{}", Uuid::new_v4()));
    tokio::fs::create_dir_all(&store)
        .await
        .context("create fresh SDK store")?;
    Client::builder()
        .homeserver_url(&config.homeserver)
        .handle_refresh_tokens()
        .request_config(RequestConfig::new().timeout(HTTP_TIMEOUT))
        .sqlite_store(&store, Some("fresh-sdk-store-key"))
        .build()
        .await
        .map_err(|_| anyhow!("build fresh SDK client failed"))
}

async fn assert_sdk_decrypts_history(client: &Client, peer: &SeededPeer) -> Result<()> {
    let room_deadline = tokio::time::Instant::now() + START_TIMEOUT;
    let room = loop {
        if let Some(room) = client.get_room(&peer.room_id) {
            break room;
        }
        client
            .sync_once(SyncSettings::default())
            .await
            .map_err(|_| anyhow!("fresh-device history sync failed"))?;
        if tokio::time::Instant::now() >= room_deadline {
            bail!("fresh SDK device did not receive the encrypted room");
        }
    };

    let backup_deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        if client.encryption().backups().are_enabled().await {
            break;
        }
        if tokio::time::Instant::now() >= backup_deadline {
            bail!("fresh SDK device did not receive the backup secret");
        }
        client
            .sync_once(SyncSettings::default())
            .await
            .map_err(|_| anyhow!("fresh-device backup-state sync failed"))?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    client
        .encryption()
        .backups()
        .download_room_keys_for_room(&peer.room_id)
        .await
        .map_err(|_| anyhow!("fresh-device backup download failed"))?;
    let decryption_deadline = tokio::time::Instant::now() + START_TIMEOUT;
    loop {
        let event = room
            .event(&peer.history_event_id, None)
            .await
            .map_err(|_| anyhow!("fresh-device event fetch failed"))?;
        if event
            .raw()
            .get_field::<Value>("content")
            .ok()
            .flatten()
            .and_then(|content| {
                content
                    .get("body")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some(peer.history_marker.as_str())
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= decryption_deadline {
            bail!("fresh SDK device did not decrypt transferred history");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn run_acquire_lane(
    process: &mut AxonProcess,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    eprintln!("matrix-oauth(acquire): acquiring and cross-signing Axon");
    let api = process.api()?;
    let account_id = acquire_axon(&api, peer, approver, secrets).await?;
    wait_account_ready(&api, account_id).await?;
    wait_axon_decrypts_or_report(process, &api, account_id, peer, secrets).await?;

    restart_after_token_expiry(process, account_id, peer, secrets, "acquire").await
}

/// Restart Axon after its access token has expired, then prove the refresh
/// token works.
///
/// Persisted state alone satisfies "active and verified" and the pre-login
/// history read, both of which Axon serves from PostgreSQL without touching
/// the homeserver. So the peer sends a new encrypted message while Axon is
/// down, and the restart counts only once Axon shows it decrypted: Axon can
/// get it only by syncing, and with the old access token expired, syncing
/// needs a successful refresh.
async fn restart_after_token_expiry(
    process: &mut AxonProcess,
    account_id: Uuid,
    peer: &SeededPeer,
    secrets: &SecretTracker,
    lane: &str,
) -> Result<()> {
    eprintln!("matrix-oauth({lane}): restarting after OAuth access-token expiry");
    process.stop().await?;
    tokio::time::sleep(Duration::from_secs(65)).await;
    let (event_id, marker) = send_live_message(peer).await?;
    process.spawn().await?;
    let api = process.api()?;
    wait_account_ready(&api, account_id).await?;
    wait_axon_decrypts_or_report(process, &api, account_id, peer, secrets).await?;
    wait_axon_shows_decrypted(
        &api,
        account_id,
        peer,
        event_id.as_str(),
        &marker,
        "message sent during the restart",
    )
    .await
}

/// Send a new encrypted message from the seeded peer. It syncs first so the
/// room key is shared with Axon's current device.
async fn send_live_message(peer: &SeededPeer) -> Result<(OwnedEventId, String)> {
    peer.client
        .sync_once(SyncSettings::default())
        .await
        .map_err(|_| anyhow!("pre-send trusted-device sync failed"))?;
    let room = peer
        .client
        .get_room(&peer.room_id)
        .ok_or_else(|| anyhow!("trusted device lost the encrypted room"))?;
    let marker = format!("matrix-oauth-live-{}", Uuid::new_v4());
    let sent = room
        .send(RoomMessageEventContent::text_plain(&marker))
        .await
        .map_err(|_| anyhow!("encrypted live message send failed"))?;
    Ok((sent.response.event_id, marker))
}

async fn run_grant_lane(
    process: &AxonProcess,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    eprintln!("matrix-oauth(grant): establishing a trusted Axon account");
    let api = process.api()?;
    let account_id = acquire_axon(&api, peer, approver, secrets).await?;
    wait_account_ready(&api, account_id).await?;

    eprintln!("matrix-oauth(grant): authorizing a fresh SDK device");
    let fresh = fresh_client(&process.config).await?;
    let flow = api.create_grant(account_id, "scan").await?;
    drive_fresh_login(&fresh, &api, account_id, flow.flow_id, approver, secrets).await?;
    let terminal = wait_grant_terminal(&api, account_id, flow.flow_id, FLOW_TIMEOUT).await?;
    if terminal.stage != "done" || terminal.error_code.is_some() {
        bail!(
            "Axon grant ended in {} ({})",
            terminal.stage,
            terminal.error_code.as_deref().unwrap_or("no_error_code")
        );
    }
    if terminal.account_id != account_id
        || terminal.qr_code_data.is_some()
        || terminal.check_code.is_some()
        || terminal.verification_uri.is_some()
    {
        bail!("grant terminal state retained stage-specific protocol material");
    }
    let trusted = fresh
        .encryption()
        .get_own_device()
        .await
        .map_err(|_| anyhow!("fresh-device trust lookup failed"))?
        .is_some_and(|device| device.is_cross_signed_by_owner());
    if !trusted {
        bail!("fresh SDK device is not cross-signed");
    }
    assert_sdk_decrypts_history(&fresh, peer).await
}

/// Take one browser sign-in through MAS's device page and return its terminal
/// state. The link and code are what a user would be shown; the harness opens
/// the link exactly as the user would, in a browser session of its own.
async fn drive_browser_sign_in(
    api: &Api,
    flow_id: Uuid,
    approver: &MasApprover,
    secrets: &SecretTracker,
    approval: Approval,
) -> Result<BrowserFlow> {
    let waiting = wait_for_flow(
        || api.browser(flow_id),
        FlowWait::Stage("waiting_for_authorization"),
        FLOW_TIMEOUT,
        "browser",
    )
    .await?;
    let uri = waiting
        .verification_uri
        .ok_or_else(|| anyhow!("browser flow omitted its verification link"))?;
    let user_code = waiting
        .user_code
        .ok_or_else(|| anyhow!("browser flow omitted its user code"))?;
    secrets.remember(uri.clone());
    secrets.remember(user_code);
    assert_waits_for_approval(|| api.browser(flow_id), "browser").await?;
    approver.act(&uri, approval).await?;
    let terminal = wait_for_flow(
        || api.browser(flow_id),
        FlowWait::Terminal,
        FLOW_TIMEOUT,
        "browser",
    )
    .await?;
    if terminal.verification_uri.is_some() || terminal.user_code.is_some() {
        bail!("browser terminal state retained its link or code");
    }
    Ok(terminal)
}

async fn run_browser_lane(
    process: &mut AxonProcess,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    let api = process.api()?;

    eprintln!("matrix-oauth(browser): checking rejection and route isolation");
    let rejected = api.create_browser().await?;
    for method in [Method::GET, Method::DELETE] {
        let (status, _) = api
            .raw(
                method,
                &format!("/v1/accounts/login/qr/{}", rejected.flow_id),
                None,
                true,
            )
            .await?;
        if status != StatusCode::NOT_FOUND {
            bail!("a browser flow was reachable through the QR routes");
        }
    }
    let rejected =
        drive_browser_sign_in(&api, rejected.flow_id, approver, secrets, Approval::Reject).await?;
    if rejected.stage != "failed" || rejected.error_code.as_deref() != Some("authorization_denied")
    {
        bail!(
            "rejected browser sign-in ended in {} ({})",
            rejected.stage,
            rejected.error_code.as_deref().unwrap_or("no_error_code")
        );
    }

    eprintln!("matrix-oauth(browser): signing in through the browser");
    let flow = api.create_browser().await?;
    let done =
        drive_browser_sign_in(&api, flow.flow_id, approver, secrets, Approval::Consent).await?;
    if done.stage != "done" || done.error_code.is_some() {
        bail!(
            "browser sign-in ended in {} ({})",
            done.stage,
            done.error_code.as_deref().unwrap_or("no_error_code")
        );
    }
    let account_id = done
        .account_id
        .ok_or_else(|| anyhow!("completed browser sign-in omitted account id"))?;
    // Nothing vouched for this device: it must not claim to be verified until
    // the recovery key below says so.
    let accounts = api.accounts().await?;
    let account = accounts
        .iter()
        .find(|account| account.account_id == account_id)
        .ok_or_else(|| anyhow!("browser sign-in account is not listed"))?;
    if account.user_id != api.expected_user_id || account.state != "active" {
        bail!("browser sign-in account is not the expected active account");
    }
    if account.verified == Some(true) {
        bail!("browser sign-in account reported verified before recovery");
    }

    eprintln!("matrix-oauth(browser): verifying with the recovery key");
    api.recover(account_id, &peer.recovery_key).await?;
    wait_account_ready(&api, account_id).await?;
    wait_axon_decrypts_or_report(process, &api, account_id, peer, secrets).await?;

    restart_after_token_expiry(process, account_id, peer, secrets, "browser").await?;

    // Last, because it ends the peer's sessions as well.
    let api = process.api()?;
    eprintln!("matrix-oauth(browser): ending every session at the authorization server");
    kill_sessions(&process.config).await?;
    wait_signed_out(&api, account_id).await?;
    eprintln!("matrix-oauth(browser): signing in again");
    let flow = api.create_browser().await?;
    let done =
        drive_browser_sign_in(&api, flow.flow_id, approver, secrets, Approval::Consent).await?;
    if done.stage != "done" || done.account_id != Some(account_id) {
        bail!(
            "signing in again ended in {} ({}), or as another account",
            done.stage,
            done.error_code.as_deref().unwrap_or("no_error_code")
        );
    }
    let account = find_account(&api, account_id).await?;
    if account.state != "active" || account.session_rejected_at.is_some() {
        bail!("signing in again did not reactivate the account and clear the reason");
    }
    Ok(())
}

/// End all of the user's sessions the way an admin does, with nothing sent to
/// Axon. Output is dropped: only the exit status may reach diagnostics.
async fn kill_sessions(config: &Config) -> Result<()> {
    let mut command = Command::new("docker");
    command
        .args(["compose", "-f"])
        .arg(&config.compose_file)
        .args(["-p", &config.compose_project])
        .args(["exec", "-T", "mas", "mas-cli", "manage", "kill-sessions"])
        .arg(config.user_id.localpart())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = tokio::task::spawn_blocking(move || command.status())
        .await
        .context("run mas-cli")?
        .context("run mas-cli")?;
    if !status.success() {
        bail!("mas-cli kill-sessions failed");
    }
    Ok(())
}

async fn find_account(api: &Api, account_id: Uuid) -> Result<Account> {
    api.accounts()
        .await?
        .into_iter()
        .find(|account| account.account_id == account_id)
        .ok_or_else(|| anyhow!("the account is no longer listed"))
}

/// Axon notices the ended session by itself and signs the account out (ADR
/// 0154). The wait is longer than the test token lifetime, because Synapse may
/// accept the old access token until it expires.
async fn wait_signed_out(api: &Api, account_id: Uuid) -> Result<()> {
    let started = tokio::time::Instant::now();
    loop {
        let account = find_account(api, account_id).await?;
        if account.state == "deactivated" {
            if account.session_rejected_at.is_none() {
                bail!("the account was signed out without a reason");
            }
            eprintln!(
                "matrix-oauth(browser): signed out after {} s",
                started.elapsed().as_secs()
            );
            return Ok(());
        }
        if started.elapsed() >= Duration::from_secs(180) {
            bail!("Axon kept the account active after its session ended");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn run_api_lane(
    process: &AxonProcess,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    eprintln!("matrix-oauth(api): checking authenticated acquisition boundaries");
    let api = process.api()?;
    let (status, _) = api
        .raw(
            Method::POST,
            "/v1/accounts/login/qr",
            Some(json!({ "expected_user_id": api.expected_user_id.as_str(), "presentation": "scan" })),
            false,
        )
        .await?;
    if status != StatusCode::UNAUTHORIZED {
        bail!("unauthenticated acquire creation was not rejected");
    }
    let (status, _) = api
        .raw(
            Method::POST,
            "/v1/accounts/login/qr",
            Some(json!({ "expected_user_id": "not-a-matrix-id", "presentation": "scan" })),
            true,
        )
        .await?;
    if status != StatusCode::BAD_REQUEST {
        bail!("invalid acquisition identity was not rejected");
    }

    let cancelled = api.create_acquire().await?;
    api.delete_acquire(cancelled.flow_id).await?;
    api.delete_acquire(cancelled.flow_id).await?;
    if wait_acquire_terminal(&api, cancelled.flow_id).await?.stage != "cancelled" {
        bail!("acquisition cancellation was not replayable");
    }

    eprintln!("matrix-oauth(api): checking authorization rejection");
    let rejected = api.create_acquire_after_cancellation().await?;
    drive_peer_grant(
        &peer.client,
        &api,
        rejected.flow_id,
        approver,
        secrets,
        Approval::Reject,
    )
    .await?;
    let rejected = wait_acquire_terminal(&api, rejected.flow_id).await?;
    if rejected.stage != "failed" || rejected.error_code.is_none() {
        bail!("authorization rejection did not produce a stable failed flow");
    }

    eprintln!("matrix-oauth(api): checking account-scoped grant boundaries");
    let account_id = acquire_axon(&api, peer, approver, secrets).await?;
    wait_account_ready(&api, account_id).await?;
    let grant = api.create_grant(account_id, "scan").await?;
    let wrong_account = Uuid::new_v4();
    let (status, _) = api
        .raw(
            Method::GET,
            &format!(
                "/v1/accounts/{wrong_account}/login-grants/qr/{}",
                grant.flow_id
            ),
            None,
            true,
        )
        .await?;
    if status != StatusCode::NOT_FOUND
        || api.grant(account_id, grant.flow_id).await?.flow_id != grant.flow_id
    {
        bail!("grant flow was not isolated to its owning account");
    }
    let malformed = format!("not-a-qr-{}", Uuid::new_v4());
    secrets.remember(malformed.clone());
    let (status, body) = api
        .raw(
            Method::POST,
            &format!(
                "/v1/accounts/{account_id}/login-grants/qr/{}/scan",
                grant.flow_id
            ),
            Some(json!({ "qr_code_data": malformed })),
            true,
        )
        .await?;
    if status != StatusCode::BAD_REQUEST || body.contains("not-a-qr-") {
        bail!("malformed QR diagnostics were not stable and secret-safe");
    }
    api.delete_grant(account_id, grant.flow_id).await?;
    api.delete_grant(account_id, grant.flow_id).await?;
    if wait_grant_terminal(&api, account_id, grant.flow_id, FLOW_TIMEOUT)
        .await?
        .stage
        != "cancelled"
    {
        bail!("grant cancellation was not replayable");
    }

    eprintln!("matrix-oauth(api): checking bounded rendezvous expiry");
    let timeout_flow = api.create_grant(account_id, "display").await?;
    let timeout_flow = wait_grant_terminal(
        &api,
        account_id,
        timeout_flow.flow_id,
        Duration::from_secs(90),
    )
    .await?;
    if timeout_flow.stage != "failed"
        || !matches!(
            timeout_flow.error_code.as_deref(),
            Some("rendezvous_expired" | "timeout")
        )
    {
        bail!("unattended grant did not fail with a bounded timeout classification");
    }
    Ok(())
}

async fn run_unsupported_lane(
    process: &AxonProcess,
    peer: &SeededPeer,
    approver: &MasApprover,
    secrets: &SecretTracker,
) -> Result<()> {
    eprintln!("matrix-oauth(unsupported): checking capability-gated acquisition");
    let api = process.api()?;
    let flow = api.create_acquire().await?;
    let _ = drive_peer_grant(
        &peer.client,
        &api,
        flow.flow_id,
        approver,
        secrets,
        Approval::Consent,
    )
    .await;
    let terminal = wait_acquire_terminal(&api, flow.flow_id).await?;
    if terminal.stage != "failed" || terminal.error_code.as_deref() != Some("unsupported") {
        bail!("missing device-authorization capability was not reported as unsupported");
    }

    eprintln!("matrix-oauth(unsupported): checking capability-gated browser sign-in");
    let flow = api.create_browser().await?;
    let terminal = wait_for_flow(
        || api.browser(flow.flow_id),
        FlowWait::Terminal,
        FLOW_TIMEOUT,
        "browser",
    )
    .await?;
    if terminal.stage != "failed" || terminal.error_code.as_deref() != Some("unsupported") {
        bail!("browser sign-in without the device grant was not reported as unsupported");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run_until_shutdown().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            // Every lower boundary maps its source to a stable harness error;
            // never print an SDK, OAuth, or HTTP source that may embed secrets.
            eprintln!("matrix-oauth: failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run_until_shutdown() -> Result<()> {
    let config = Config::load()?;
    let mode = config.mode.clone();
    let secrets = SecretTracker::default();
    let mut process = AxonProcess::prepare(config.clone(), &secrets)?;

    let lane_result = tokio::select! {
        // Keep startup cancellable while retaining the process outside this
        // future so the common stop, reap, and disclosure scan always run.
        result = async {
            process.spawn().await?;
            run_lane(&mut process, &config, &secrets).await
        } => result,
        _ = shutdown_signal() => Err(anyhow!("harness interrupted")),
    };
    let stop_result = process.stop().await;
    let log_path = process.log_path.clone();
    // `stop` retains ownership on every failure. Drop is the final kill/reap
    // fallback, and the disclosure scan runs only after the log is quiescent.
    drop(process);
    let scan_result = secrets.assert_absent_from(&log_path);
    combine_run_outcomes(lane_result, stop_result, scan_result)?;

    eprintln!("matrix-oauth({mode}): passed");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn run_lane(
    process: &mut AxonProcess,
    config: &Config,
    secrets: &SecretTracker,
) -> Result<()> {
    let peer = seed_trusted_peer(config, secrets).await?;
    let approver = MasApprover {
        base: config.mas_base.clone(),
        username: "alice".to_owned(),
        password: config.matrix_password.clone(),
    };

    match config.mode.as_str() {
        "api" => run_api_lane(process, &peer, &approver, secrets).await?,
        "acquire" => run_acquire_lane(process, &peer, &approver, secrets).await?,
        "grant" => run_grant_lane(process, &peer, &approver, secrets).await?,
        "browser" => run_browser_lane(process, &peer, &approver, secrets).await?,
        "unsupported" => run_unsupported_lane(process, &peer, &approver, secrets).await?,
        _ => unreachable!(),
    }
    Ok(())
}

fn combine_run_outcomes(
    lane_result: Result<()>,
    stop_result: Result<()>,
    scan_result: Result<()>,
) -> Result<()> {
    let mut failures = Vec::new();
    if let Err(error) = lane_result {
        failures.push(format!("lane failed: {error}"));
    }
    if let Err(error) = stop_result {
        failures.push(format!("Axon shutdown failed: {error}"));
    }
    if let Err(error) = scan_result {
        failures.push(format!("Axon log disclosure check failed: {error}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!(failures.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };

    use anyhow::anyhow;

    use super::{
        assert_mas_decision, bounded_body, combine_run_outcomes, observe_history,
        redact_stall_log_line, trusted_session, wait_for_health, Api, Approval, Config,
        HistoryObservation, SecretTracker, Timeline, TimelineEvent, TimelinePoll, BODY_LIMIT,
    };

    #[test]
    fn stall_log_lines_keep_the_message_and_numeric_counters_only() {
        let line = "2026-10-16T00:57:35.123456Z DEBUG axon_sync::redecrypt: re-decrypted UTD account_id=0a1b room_id=!abc:localhost event_id=$ev error=\"boom with secret text\"";
        assert_eq!(
            redact_stall_log_line(line, &[]).as_deref(),
            Some("00:57:35 DEBUG axon_sync::redecrypt re-decrypted UTD")
        );
        let counted = "2026-10-16T00:57:35Z  INFO axon_sync::redecrypt: sweeping pending UTDs account_id=x count=3 scope=AllPending";
        assert_eq!(
            redact_stall_log_line(counted, &[]).as_deref(),
            Some("00:57:35 INFO axon_sync::redecrypt sweeping pending UTDs count=3")
        );
    }

    #[test]
    fn stall_log_lines_strip_ansi_and_accept_sdk_backup_errors() {
        let line = "\u{1b}[2m2026-10-16T01:00:00Z\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m \u{1b}[2mmatrix_sdk::encryption::backups\u{1b}[0m: failed to download room key";
        assert_eq!(
            redact_stall_log_line(line, &[]).as_deref(),
            Some("01:00:00 ERROR matrix_sdk::encryption::backups failed to download room key")
        );
    }

    #[test]
    fn stall_log_lines_outside_the_allowlist_are_dropped() {
        // Wrong target, and an ordinary axon_sync line below WARN.
        assert_eq!(
            redact_stall_log_line("2026-10-16T00:00:00Z INFO sqlx::query: select 1", &[]),
            None
        );
        assert_eq!(
            redact_stall_log_line(
                "2026-10-16T00:00:00Z INFO axon_sync::engine: sync service started",
                &[]
            ),
            None
        );
        // WARN from any axon_sync target is allowed.
        assert!(redact_stall_log_line(
            "2026-10-16T00:00:00Z WARN axon_sync::engine: no active accounts; sync engine idle",
            &[]
        )
        .is_some());
    }

    #[test]
    fn stall_log_lines_naming_or_containing_secrets_are_dropped_whole() {
        let named = "2026-10-16T00:00:00Z WARN axon_sync::backup: stored recovery_key for account";
        assert_eq!(redact_stall_log_line(named, &[]), None);
        let tracked = "2026-10-16T00:00:00Z WARN axon_sync::backup: leaked hunter2-runtime-value";
        assert_eq!(
            redact_stall_log_line(tracked, &["hunter2-runtime-value".to_owned()]),
            None
        );
    }

    #[test]
    fn stall_log_messages_drop_ids_and_interpolated_error_text() {
        let line = "2026-10-16T00:00:00Z WARN axon_sync::backup: failed to fetch keys for !room:server event $abc123: M_UNKNOWN secret sdk text";
        assert_eq!(
            redact_stall_log_line(line, &[]).as_deref(),
            Some("00:00:00 WARN axon_sync::backup failed to fetch keys for … event …")
        );
        let handle = "2026-10-16T00:00:00Z WARN axon_sync::backup: lookup for @alice:server done";
        assert_eq!(
            redact_stall_log_line(handle, &[]).as_deref(),
            Some("00:00:00 WARN axon_sync::backup lookup for … done")
        );
    }

    #[test]
    fn stall_log_marks_dropped_words_and_keeps_the_startup_sweep_summary() {
        let retry = "2026-10-16T00:00:00Z WARN axon_sync::backup: retrying 3 times";
        assert_eq!(
            redact_stall_log_line(retry, &[]).as_deref(),
            Some("00:00:00 WARN axon_sync::backup retrying … times")
        );
        let sweep = "2026-10-16T00:00:00Z INFO axon_sync::engine: startup UTD re-decryption sweep completed selected=4 attempted=4 decrypted=0 still_pending=4 startup_marked=2";
        assert_eq!(
            redact_stall_log_line(sweep, &[]).as_deref(),
            Some("00:00:00 INFO axon_sync::engine startup UTD re-decryption sweep completed selected=4 attempted=4 decrypted=0 still_pending=4 startup_marked=2")
        );
    }

    #[test]
    fn stall_log_lines_truncate_on_a_char_boundary() {
        let word = "é".repeat(60);
        let line = format!("2026-10-16T00:00:00Z WARN axon_sync::backup: {word}");
        // Non-ASCII words are dropped outright, and a long line must not panic.
        assert_eq!(redact_stall_log_line(&line, &[]), None);
        let many = "ok ".repeat(100);
        let long = format!("2026-10-16T00:00:00Z WARN axon_sync::backup: {many}");
        assert!(redact_stall_log_line(&long, &[]).expect("kept").len() <= 200);
    }

    #[tokio::test]
    async fn trusted_login_validates_identity_and_redacts_errors_and_redirects() {
        let token = "opaque-runtime-protocol-material";
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("read test server address");
        let server = thread::spawn(move || {
            let valid = serde_json::json!({
                "access_token": token, "user_id": "@alice:localhost", "device_id": "TRUSTED"
            })
            .to_string();
            let wrong = serde_json::json!({
                "access_token": token, "user_id": "@other:localhost", "device_id": "TRUSTED"
            })
            .to_string();
            for (status, body) in [
                ("200 OK", valid.as_str()),
                ("200 OK", wrong.as_str()),
                ("401 Unauthorized", token),
                ("302 Found", token),
            ] {
                let (mut stream, _) = listener.accept().expect("accept login request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("bound login request read");
                let mut request = [0_u8; 4096];
                let size = stream.read(&mut request).expect("read login request");
                assert!(request[..size].starts_with(b"POST /_matrix/client/v3/login "));
                write!(stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nLocation: http://127.0.0.1:9/\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).expect("write login response");
            }
        });
        let config = Config {
            mode: "api".into(),
            homeserver: "http://127.0.0.1:9".into(),
            mas_base: reqwest::Url::parse(&format!("http://{address}/"))
                .expect("parse test MAS endpoint"),
            database_url: String::new(),
            matrix_password: token.into(),
            user_id: "@alice:localhost".try_into().expect("parse test user"),
            trusted_device_id: "TRUSTED".into(),
            run_dir: Default::default(),
            axon_bin: Default::default(),
            axon_port: 0,
            compose_file: Default::default(),
            compose_project: String::new(),
        };
        let secrets = SecretTracker::default();
        let session = trusted_session(&config, &secrets)
            .await
            .expect("valid login succeeds");
        assert_eq!(session.meta.user_id, config.user_id);
        assert_eq!(session.meta.device_id.as_str(), config.trusted_device_id);
        assert!(secrets
            .0
            .lock()
            .expect("secret tracker lock")
            .iter()
            .any(|value| value == token));
        for expected in [
            "trusted-device login returned an unexpected identity or empty token",
            "trusted-device password login returned HTTP 401",
            "trusted-device password login returned HTTP 302",
        ] {
            let Err(error) = trusted_session(&config, &secrets).await else {
                panic!("invalid login unexpectedly succeeded");
            };
            let error = error.to_string();
            assert_eq!(error, expected);
            assert!(!error.contains(token));
        }
        server.join().expect("join test server");
    }

    #[tokio::test]
    async fn history_poll_classifies_http_and_schema_failures_without_response_text() {
        // Treat the same opaque sentinel as an access token, body, and schema
        // error input. None of them may be incorporated into diagnostics.
        let opaque = "opaque-runtime-protocol-material";
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("read test server address");
        let server = thread::spawn(move || {
            for (status, body) in [("401 Unauthorized", opaque), ("200 OK", opaque)] {
                let (mut stream, _) = listener.accept().expect("accept test request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("bound test request read");
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .expect("write test response");
            }
        });
        let api = Api::new(
            format!("http://{address}"),
            opaque.into(),
            "@alice:localhost".into(),
        )
        .expect("build test API");
        let account_id = uuid::Uuid::new_v4();
        for expected in [
            HistoryObservation::HttpStatus(401),
            HistoryObservation::InvalidResponse,
        ] {
            let observation = observe_history(
                api.timeline(account_id, "!room:localhost").await,
                opaque,
                opaque,
            );
            assert_eq!(observation, expected);
            assert!(!observation.to_string().contains(opaque));
        }
        server.join().expect("join test server");
    }

    #[test]
    fn history_requires_the_seeded_event_and_distinguishes_stalled_decryption() {
        let event_id = "$expected:localhost";
        let marker = "opaque-runtime-protocol-material";
        let cases = [
            (
                "$other:localhost",
                "m.room.message",
                false,
                Some(marker),
                HistoryObservation::MissingEvent,
            ),
            (
                event_id,
                "m.room.encrypted",
                false,
                None,
                HistoryObservation::EncryptedEvent,
            ),
            (
                event_id,
                "m.room.message",
                true,
                None,
                HistoryObservation::RedactedEvent,
            ),
            (
                event_id,
                marker,
                false,
                Some(marker),
                HistoryObservation::UnexpectedEventType,
            ),
            (
                event_id,
                "m.room.message",
                false,
                Some("wrong body"),
                HistoryObservation::BodyMismatch,
            ),
            (
                event_id,
                "m.room.message",
                false,
                Some(marker),
                HistoryObservation::Decrypted,
            ),
        ];
        for (actual_id, event_type, redacted, body, expected) in cases {
            let observation = observe_history(
                TimelinePoll::Timeline(Timeline {
                    events: vec![TimelineEvent {
                        event_id: actual_id.into(),
                        event_type: event_type.into(),
                        redacted,
                        body: body.map(str::to_owned),
                    }],
                }),
                event_id,
                marker,
            );
            assert_eq!(observation, expected);
            assert!(!observation.to_string().contains(marker));
            assert!(!observation.to_string().contains(event_id));
        }
    }

    #[tokio::test]
    async fn bounded_body_rejects_an_unfinished_chunked_response() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("read test server address");
        let (release_send, release_receive) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept test request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .expect("write test headers");
            let payload = vec![b'x'; BODY_LIMIT + 1];
            write!(stream, "{:x}\r\n", payload.len()).expect("write test chunk length");
            let _ = stream.write_all(&payload);
            let _ = stream.write_all(b"\r\n");
            let _ = stream.flush();
            let _ = release_receive.recv_timeout(Duration::from_secs(5));
        });

        let response = reqwest::get(format!("http://{address}"))
            .await
            .expect("request chunked test response");
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            bounded_body(response, "test read failed", "test body exceeded limit"),
        )
        .await;
        let _ = release_send.send(());
        server.join().expect("join test server");

        let error = result
            .expect("body limit must be enforced before the stream ends")
            .expect_err("oversized chunked body must fail")
            .to_string();
        assert_eq!(error, "test body exceeded limit");
    }

    #[tokio::test]
    async fn health_wait_reports_a_child_that_exited() {
        let mut child = Command::new(std::env::current_exe().expect("find test executable"))
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn short-lived test child");
        tokio::time::sleep(Duration::from_millis(100)).await;

        let error = tokio::time::timeout(Duration::from_secs(2), wait_for_health(9, &mut child))
            .await
            .expect("exited child must be reported without the startup timeout")
            .expect_err("exited child must fail its health wait")
            .to_string();
        let _ = child.wait();

        assert!(error.starts_with("axon-server exited before becoming healthy with "));
    }

    #[test]
    fn run_outcomes_retain_lane_and_disclosure_failures() {
        let error = combine_run_outcomes(
            Err(anyhow!("stable lane failure")),
            Ok(()),
            Err(anyhow!("stable disclosure failure")),
        )
        .expect_err("combined failures must fail the lane")
        .to_string();

        assert!(error.contains("lane failed: stable lane failure"));
        assert!(error.contains("Axon log disclosure check failed: stable disclosure failure"));
    }

    #[test]
    fn mas_decision_requires_the_action_specific_result_element() {
        let consent = r#"<div class="icon success"><svg></svg></div>"#;
        let rejected = r#"<div class="icon invalid"><svg></svg></div>"#;

        assert!(assert_mas_decision(consent, Approval::Consent).is_ok());
        assert!(assert_mas_decision(rejected, Approval::Reject).is_ok());
        assert!(assert_mas_decision(consent, Approval::Reject).is_err());
        assert!(assert_mas_decision(rejected, Approval::Consent).is_err());
    }

    #[test]
    fn mas_decision_rejects_generic_success_text_and_pending_forms() {
        assert!(
            assert_mas_decision(r#"<p class="text-success">success</p>"#, Approval::Consent)
                .is_err()
        );
        assert!(assert_mas_decision(
            r#"<div class="icon success"></div><button name="action">approve</button>"#,
            Approval::Consent
        )
        .is_err());
    }
}
