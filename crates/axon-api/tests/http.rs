//! DB-gated HTTP integration tests: drive the real router against Postgres.
//!
//! These seed a few rows through the `Store` API, then exercise the `/v1/`
//! handlers via `tower`'s `oneshot` and assert on status codes and the JSON
//! envelope. Like the store tests they need a database and are `#[ignore]`d by
//! default:
//!
//! ```sh
//! docker compose up -d postgres
//! # 5432 is the default; use your compose host port (e.g. 5433 if 5432 is taken).
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-api -- --ignored
//! ```
//!
//! Every `/v1/` route requires a bearer token (M7b); the router here is built
//! with a [`StubTokenVerifier`] that accepts [`TEST_TOKEN`], and the request
//! helpers attach it. The auth gate itself is exercised by the
//! `auth_gate_*` tests below.

#[path = "http/base_path.rs"]
mod base_path;
mod common;
#[path = "http/image_pack_management.rs"]
mod image_pack_management;
#[path = "http/image_packs.rs"]
mod image_packs;
#[path = "http/linked_events.rs"]
mod linked_events;
#[path = "http/polls.rs"]
mod polls;
#[path = "http/room_bridge.rs"]
mod room_bridge;
#[path = "http/room_details.rs"]
mod room_details;
#[path = "http/room_previews.rs"]
mod room_previews;
#[path = "http/room_state_avatars.rs"]
mod room_state_avatars;
#[path = "http/stream_tickets.rs"]
mod stream_tickets;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axon_api::{
    AccountLifecycle, AppState, MatrixOAuthBrowserError, MatrixOAuthBrowserFlowDto,
    MatrixOAuthBrowserService, MatrixOAuthBrowserStage, MatrixOAuthQrAcquireService,
    MatrixOAuthQrError, MatrixOAuthQrFlowDto, MatrixOAuthQrGrantError, MatrixOAuthQrGrantFlowDto,
    MatrixOAuthQrGrantService, MatrixOAuthQrPresentation, MatrixOAuthQrStage, MediaProxy,
    RedecryptUtdsStats,
};
use axon_store::{
    AccountDataUpsert, AccountState, NewEvent, RoomInviteSnapshot, RoomStateRedaction,
    RoomStateUpsert, RoomUnreadCounts, Store,
};
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use common::{
    with_isolated_preference, ConfiguredMediaProxy, DeleteOutcome, GrowingOutcome, ImportTokenCall,
    LoginCall, LoginOutcome, LogoutOutcome, MediaOutcome, RecoverOutcome, RedecryptOutcome,
    StubDeviceList, StubLifecycle, StubMediaProxy, StubMemberProfiles, StubSender, StubSyncState,
    StubTokenVerifier, StubTrust, StubVerification, VerifyCall, VerifyOutcome, TEST_TOKEN,
};
use serde_json::{json, Value};
use tower::ServiceExt; // for `oneshot`
use uuid::Uuid;

async fn store() -> Store {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
    Store::connect(&url, 5).await.expect("connect + migrate")
}

/// The default `Authorization` header value the helpers send.
fn bearer() -> String {
    format!("Bearer {TEST_TOKEN}")
}

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture logs down to `TRACE` while the requests run.
async fn logged<F: std::future::Future<Output = ()>>(requests: F) -> String {
    use tracing::instrument::WithSubscriber;

    let output = Arc::new(Mutex::new(Vec::new()));
    let writer = LogWriter(output.clone());
    let subscriber = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish(),
    );
    // While exactly one dispatcher is registered, tracing-core registers a
    // callsite against the default subscriber of whichever thread hits it
    // first. A parallel test's thread has none, so an event this test expects
    // would be cached as "never" and dropped. A second, inert dispatcher kept
    // alive makes every callsite's interest account for this subscriber.
    let inert = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    requests.with_subscriber(subscriber).await;
    drop(inert);
    let logs = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    logs
}

/// Lowest-level request driver, shared by [`request_parts`],
/// [`request_text_parts`], and [`get_media_bytes`]: builds the request
/// (optional JSON body, optional `Authorization` header, optional one extra
/// header), runs it, and returns the raw response parts — `(status,
/// response headers, raw body bytes)`.
async fn send_request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    auth: Option<&str>,
    extra_header: Option<(&str, &str)>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = auth {
        builder = builder.header("authorization", value);
    }
    if let Some((name, value)) = extra_header {
        builder = builder.header(name, value);
    }
    let req = match &body {
        Some(value) => builder
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.expect("request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, headers, bytes.to_vec())
}

/// Optional JSON body, optional full `Authorization` header value (the auth
/// tests pass a wrong value or `None`). Returns `(status, response headers,
/// parsed body)`; the body is `Null` for empty responses (e.g. a 204 or a
/// pre-handler rejection).
async fn request_parts(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    auth: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, bytes) = send_request(app, method, uri, body, auth, None).await;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    (status, headers, json)
}

/// As [`request_parts`], but returns the raw body bytes decoded as UTF-8 text.
/// Used for non-JSON responses such as the browser fallback page.
async fn request_text_parts(
    app: &axum::Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let (status, headers, bytes) = send_request(app, method, uri, None, auth, None).await;
    let body = String::from_utf8(bytes).expect("utf-8 body");
    (status, headers, body)
}

/// As [`request_parts`], dropping the response headers — the common case.
async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    auth: Option<&str>,
) -> (StatusCode, Value) {
    let (status, _headers, json) = request_parts(app, method, uri, body, auth).await;
    (status, json)
}

/// Authenticated `GET`.
async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    request(app, "GET", uri, None, Some(&bearer())).await
}

/// Authenticated `GET` returning raw response bytes (not JSON) plus headers —
/// for the media/thumbnail routes' binary `200`/`206`/`304` responses, with an
/// optional `If-None-Match` request header for conditional-GET tests.
async fn get_media_bytes(
    app: &axum::Router,
    uri: &str,
    if_none_match: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    send_request(
        app,
        "GET",
        uri,
        None,
        Some(&bearer()),
        if_none_match.map(|etag| ("if-none-match", etag)),
    )
    .await
}

async fn insert_message(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    ts: i64,
    body: &str,
) -> String {
    let event_id = format!("$evt-{}:localhost", Uuid::new_v4());
    let content = json!({ "msgtype": "m.text", "body": body });
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: ts,
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: json!({ "type": "m.room.message", "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: Some(body),
        })
        .await
        .expect("insert message");
    event_id
}

/// Insert an event carrying an explicit `relates_to` (and sender) — the shape the
/// M8 aggregation reads resolve over. The text body, if present, is lifted into
/// `decrypted_body_text` like the live ingestion path. Returns its event_id.
#[allow(clippy::too_many_arguments)]
async fn insert_relation(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    sender: &str,
    ts: i64,
    event_type: &str,
    content: Value,
    relates_to: Value,
) -> String {
    let event_id = format!("$rel-{}:localhost", Uuid::new_v4());
    let body = content
        .get("body")
        .and_then(|b| b.as_str())
        .map(str::to_owned);
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender,
            origin_ts: ts,
            event_type,
            content: Some(content.clone()),
            raw_event: json!({ "type": event_type, "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: Some(relates_to),
            decrypted_body_text: body.as_deref(),
        })
        .await
        .expect("insert relation");
    event_id
}

/// Redact `target` with an `m.room.redaction` event.
async fn insert_redaction(store: &Store, account_id: Uuid, room_id: &str, ts: i64, target: &str) {
    let event_id = format!("$red-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: ts,
            event_type: "m.room.redaction",
            content: Some(json!({})),
            raw_event: json!({ "type": "m.room.redaction", "redacts": target }),
            megolm_session_id: None,
            redacts: Some(target),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert redaction");
}

/// Build the read-API router over `store` with throwaway stubs for the ports the
/// read endpoints don't touch (sender, lifecycle, verify, trust, media).
fn read_app(store: Store) -> axum::Router {
    axon_api::router(read_state(store))
}

fn read_state(store: Store) -> AppState {
    sender_state(store, Arc::new(StubSender::ok("$unused:localhost")))
}

fn sender_state(store: Store, sender: Arc<StubSender>) -> AppState {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    AppState::new(
        store,
        live,
        sender,
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    )
}

/// Build a router whose lifecycle routes are backed by `lifecycle`, gated by a
/// [`StubTokenVerifier`] that accepts [`TEST_TOKEN`]. The sender and live bus are
/// unused by these paths.
fn lifecycle_app(store: Store, lifecycle: Arc<dyn AccountLifecycle>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        lifecycle,
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ))
}

struct StubMatrixOAuthQr {
    flow_id: Uuid,
    calls: Mutex<Vec<&'static str>>,
}

impl StubMatrixOAuthQr {
    fn new(flow_id: Uuid) -> Self {
        Self {
            flow_id,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn flow(
        &self,
        presentation: MatrixOAuthQrPresentation,
        stage: MatrixOAuthQrStage,
    ) -> MatrixOAuthQrFlowDto {
        MatrixOAuthQrFlowDto {
            flow_id: self.flow_id,
            expected_user_id: "@alice:example.org".to_owned(),
            presentation,
            stage,
            qr_code_data: (stage == MatrixOAuthQrStage::QrReady).then(|| "opaque-qr".to_owned()),
            check_code: (stage == MatrixOAuthQrStage::CheckCodeToDisplay).then(|| "42".to_owned()),
            authorization_user_code: (stage == MatrixOAuthQrStage::WaitingForAuthorization)
                .then(|| "ABCD-EFGH".to_owned()),
            verification_uri: None,
            account_id: None,
            error_code: None,
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MatrixOAuthQrAcquireService for StubMatrixOAuthQr {
    async fn create(
        &self,
        expected_user_id: &str,
        presentation: MatrixOAuthQrPresentation,
    ) -> Result<MatrixOAuthQrFlowDto, MatrixOAuthQrError> {
        assert_eq!(expected_user_id, "@alice:example.org");
        self.calls.lock().unwrap().push("create");
        Ok(self.flow(presentation, MatrixOAuthQrStage::Starting))
    }

    async fn get(&self, flow_id: Uuid) -> Result<MatrixOAuthQrFlowDto, MatrixOAuthQrError> {
        assert_eq!(flow_id, self.flow_id);
        self.calls.lock().unwrap().push("get");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Display,
            MatrixOAuthQrStage::QrReady,
        ))
    }

    async fn submit_scan(
        &self,
        flow_id: Uuid,
        qr_code_data: &str,
    ) -> Result<MatrixOAuthQrFlowDto, MatrixOAuthQrError> {
        assert_eq!(flow_id, self.flow_id);
        assert_eq!(qr_code_data, "opaque-qr");
        self.calls.lock().unwrap().push("scan");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Scan,
            MatrixOAuthQrStage::CheckCodeToDisplay,
        ))
    }

    async fn submit_check_code(
        &self,
        flow_id: Uuid,
        check_code: &str,
    ) -> Result<MatrixOAuthQrFlowDto, MatrixOAuthQrError> {
        assert_eq!(flow_id, self.flow_id);
        assert_eq!(check_code, "42");
        self.calls.lock().unwrap().push("check");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Display,
            MatrixOAuthQrStage::WaitingForAuthorization,
        ))
    }

    async fn cancel(&self, flow_id: Uuid) -> Result<(), MatrixOAuthQrError> {
        assert_eq!(flow_id, self.flow_id);
        self.calls.lock().unwrap().push("cancel");
        Ok(())
    }
}

fn matrix_oauth_qr_app(store: Store, service: Arc<StubMatrixOAuthQr>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(
        AppState::new(
            store,
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_matrix_oauth_acquire(service),
    )
}

/// Browser sign-in port double. `qr_flow_id` stands for a flow that exists
/// but belongs to the QR route family, which this surface must not see.
struct StubMatrixOAuthBrowser {
    flow_id: Uuid,
    qr_flow_id: Uuid,
    calls: Mutex<Vec<&'static str>>,
}

impl StubMatrixOAuthBrowser {
    fn new(flow_id: Uuid, qr_flow_id: Uuid) -> Self {
        Self {
            flow_id,
            qr_flow_id,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn flow(&self, stage: MatrixOAuthBrowserStage) -> MatrixOAuthBrowserFlowDto {
        let waiting = stage == MatrixOAuthBrowserStage::WaitingForAuthorization;
        MatrixOAuthBrowserFlowDto {
            flow_id: self.flow_id,
            expected_user_id: "@alice:example.org".to_owned(),
            stage,
            verification_uri: waiting
                .then(|| "https://auth.example.org/link?code=WDJB-MJHT".to_owned()),
            user_code: waiting.then(|| "WDJB-MJHT".to_owned()),
            account_id: None,
            error_code: None,
            cancel_reason: None,
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    fn not_found(flow_id: Uuid) -> MatrixOAuthBrowserError {
        MatrixOAuthBrowserError::NotFound(format!(
            "Matrix OAuth browser sign-in flow {flow_id} not found"
        ))
    }
}

#[async_trait]
impl MatrixOAuthBrowserService for StubMatrixOAuthBrowser {
    async fn create(
        &self,
        expected_user_id: &str,
    ) -> Result<MatrixOAuthBrowserFlowDto, MatrixOAuthBrowserError> {
        self.calls.lock().unwrap().push("create");
        match expected_user_id {
            "@alice:example.org" => Ok(self.flow(MatrixOAuthBrowserStage::Starting)),
            "@busy:example.org" => Err(MatrixOAuthBrowserError::Conflict(
                "a Matrix OAuth login is already in progress for this Matrix user".to_owned(),
            )),
            "@full:example.org" => Err(MatrixOAuthBrowserError::TooMany(
                "too many Matrix OAuth login flows are active or retained; retry later".to_owned(),
            )),
            _ => Err(MatrixOAuthBrowserError::InvalidRequest(
                "expected_user_id is not a valid Matrix user ID".to_owned(),
            )),
        }
    }

    async fn get(
        &self,
        flow_id: Uuid,
    ) -> Result<MatrixOAuthBrowserFlowDto, MatrixOAuthBrowserError> {
        self.calls.lock().unwrap().push("get");
        if flow_id != self.flow_id {
            return Err(Self::not_found(flow_id));
        }
        Ok(self.flow(MatrixOAuthBrowserStage::WaitingForAuthorization))
    }

    async fn cancel(&self, flow_id: Uuid) -> Result<(), MatrixOAuthBrowserError> {
        self.calls.lock().unwrap().push("cancel");
        if flow_id == self.qr_flow_id {
            return Err(Self::not_found(flow_id));
        }
        Ok(())
    }
}

fn matrix_oauth_browser_app(store: Store, service: Arc<StubMatrixOAuthBrowser>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(
        AppState::new(
            store,
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_matrix_oauth_browser(service),
    )
}

struct StubMatrixOAuthQrGrant {
    account_id: Uuid,
    flow_id: Uuid,
    calls: Mutex<Vec<&'static str>>,
}

impl StubMatrixOAuthQrGrant {
    fn new(account_id: Uuid, flow_id: Uuid) -> Self {
        Self {
            account_id,
            flow_id,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn flow(
        &self,
        presentation: MatrixOAuthQrPresentation,
        stage: MatrixOAuthQrStage,
    ) -> MatrixOAuthQrGrantFlowDto {
        MatrixOAuthQrGrantFlowDto {
            flow_id: self.flow_id,
            account_id: self.account_id,
            presentation,
            stage,
            qr_code_data: (stage == MatrixOAuthQrStage::QrReady)
                .then(|| "opaque-grant-qr".to_owned()),
            check_code: (stage == MatrixOAuthQrStage::CheckCodeToDisplay).then(|| "42".to_owned()),
            verification_uri: (stage == MatrixOAuthQrStage::WaitingForAuthorization)
                .then(|| "https://auth.example.org/device".to_owned()),
            error_code: None,
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MatrixOAuthQrGrantService for StubMatrixOAuthQrGrant {
    async fn create(
        &self,
        account_id: Uuid,
        presentation: MatrixOAuthQrPresentation,
    ) -> Result<MatrixOAuthQrGrantFlowDto, MatrixOAuthQrGrantError> {
        assert_eq!(account_id, self.account_id);
        self.calls.lock().unwrap().push("create");
        Ok(self.flow(presentation, MatrixOAuthQrStage::Starting))
    }

    async fn get(
        &self,
        account_id: Uuid,
        flow_id: Uuid,
    ) -> Result<MatrixOAuthQrGrantFlowDto, MatrixOAuthQrGrantError> {
        if (account_id, flow_id) != (self.account_id, self.flow_id) {
            return Err(MatrixOAuthQrGrantError::NotFound(
                "Matrix OAuth QR grant flow not found".to_owned(),
            ));
        }
        self.calls.lock().unwrap().push("get");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Display,
            MatrixOAuthQrStage::QrReady,
        ))
    }

    async fn submit_scan(
        &self,
        account_id: Uuid,
        flow_id: Uuid,
        qr_code_data: &str,
    ) -> Result<MatrixOAuthQrGrantFlowDto, MatrixOAuthQrGrantError> {
        if (account_id, flow_id) != (self.account_id, self.flow_id) {
            return Err(MatrixOAuthQrGrantError::NotFound(
                "Matrix OAuth QR grant flow not found".to_owned(),
            ));
        }
        assert_eq!(qr_code_data, "opaque-grant-qr");
        self.calls.lock().unwrap().push("scan");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Scan,
            MatrixOAuthQrStage::CheckCodeToDisplay,
        ))
    }

    async fn submit_check_code(
        &self,
        account_id: Uuid,
        flow_id: Uuid,
        check_code: &str,
    ) -> Result<MatrixOAuthQrGrantFlowDto, MatrixOAuthQrGrantError> {
        if (account_id, flow_id) != (self.account_id, self.flow_id) {
            return Err(MatrixOAuthQrGrantError::NotFound(
                "Matrix OAuth QR grant flow not found".to_owned(),
            ));
        }
        assert_eq!(check_code, "42");
        self.calls.lock().unwrap().push("check");
        Ok(self.flow(
            MatrixOAuthQrPresentation::Display,
            MatrixOAuthQrStage::WaitingForAuthorization,
        ))
    }

    async fn cancel(&self, account_id: Uuid, flow_id: Uuid) -> Result<(), MatrixOAuthQrGrantError> {
        if (account_id, flow_id) != (self.account_id, self.flow_id) {
            return Ok(());
        }
        self.calls.lock().unwrap().push("cancel");
        Ok(())
    }
}

fn matrix_oauth_qr_grant_app(store: Store, service: Arc<StubMatrixOAuthQrGrant>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(
        AppState::new(
            store,
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_matrix_oauth_grant(service),
    )
}

/// Build a router whose verify routes are backed by `verify` (other ports unused).
fn verify_app(store: Store, verify: Arc<dyn axon_api::VerificationService>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        verify,
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ))
}

/// Build a router whose verification-bundle route is backed by `trust` (other
/// ports unused).
fn trust_app(store: Store, trust: Arc<dyn axon_api::SenderTrustService>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        trust,
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ))
}

/// Build a router whose device-list route is backed by `devices` (other ports
/// unused).
fn devices_app(store: Store, devices: Arc<dyn axon_api::DeviceListService>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        devices,
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ))
}

/// Build a router whose media route is backed by `media` (other ports unused).
fn media_app(store: Store, media: Arc<dyn MediaProxy>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        media,
        None,
    ))
}

/// `mimetype` is optional: pass `None` when the test doesn't care about
/// `Content-Type` derivation, or `Some(...)` (e.g. for the thumbnail route's
/// `Content-Type` assertions) to declare `info.mimetype`.
async fn insert_media_event(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    mxc_url: &str,
    mimetype: Option<&str>,
) -> String {
    let event_id = format!("$media-{}:localhost", Uuid::new_v4());
    let content = match mimetype {
        Some(mimetype) => json!({
            "msgtype": "m.image",
            "body": "image.png",
            "url": mxc_url,
            "info": { "mimetype": mimetype }
        }),
        None => json!({
            "msgtype": "m.image",
            "body": "image.png",
            "url": mxc_url
        }),
    };
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: json!({ "type": "m.room.message", "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert media event");
    event_id
}

async fn insert_custom_reaction(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    mxc: &str,
) -> String {
    let event_id = format!("$reaction-{}:localhost", Uuid::new_v4());
    let content = json!({ "m.relates_to": {
        "rel_type": "m.annotation", "event_id": "$target:localhost", "key": mxc
    }});
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type: "m.reaction",
            content: Some(content.clone()),
            raw_event: json!({ "type": "m.reaction", "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .unwrap();
    event_id
}

/// The reaction key alone is enough to resolve plaintext media; no image
/// attachment or pack metadata needs to exist for this URL.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn custom_reaction_media_download_thumbnail_and_redaction() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@reaction-media-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!reaction-media-{}:localhost", Uuid::new_v4());
    let media_id = Uuid::new_v4().simple().to_string();
    let mxc = format!("mxc://example.org/{media_id}");
    let event_id = insert_custom_reaction(&store, account_id, &room_id, &mxc).await;
    let media = Arc::new(ConfiguredMediaProxy::ok(b"\x89PNG\r\n\x1a\nreaction-image"));
    let app = media_app(store.clone(), media.clone());
    let path = format!("/v1/media/{account_id}/example.org/{media_id}");
    let thumb = format!("{path}/thumbnail?width=32&height=32");
    for uri in [&path, &thumb] {
        let (status, headers, bytes) = get_media_bytes(&app, uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nreaction-image");
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(headers["x-content-type-options"], "nosniff");
    }
    assert_eq!(media.calls().len(), 1);
    assert_eq!(media.calls()[0].account_id, account_id);
    assert_eq!(media.calls()[0].mxc_url, mxc);
    assert!(media.calls()[0].encrypted_file.is_none());
    assert_eq!(media.thumbnail_calls().len(), 1);
    assert_eq!(media.thumbnail_calls()[0].mxc_url, mxc);
    assert_eq!(media.thumbnail_calls()[0].account_id, account_id);
    assert_eq!(media.thumbnail_calls()[0].spec.width, 32);
    assert_eq!(media.thumbnail_calls()[0].spec.height, 32);

    let redaction_id = format!("$redact-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &redaction_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_001,
            event_type: "m.room.redaction",
            content: Some(json!({})),
            raw_event: json!({ "type": "m.room.redaction", "redacts": event_id }),
            megolm_session_id: None,
            redacts: Some(&event_id),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .unwrap();
    for uri in [&path, &thumb] {
        let (status, _, _) = get_media_bytes(&app, uri, Some("*")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert_eq!(media.calls().len(), 1);
    assert_eq!(media.thumbnail_calls().len(), 1);

    // Redacting a redaction does not restore its target in Matrix. The
    // canonical timeline mask uses the pointer even when content is stripped.
    sqlx_core::query::query(
        "UPDATE events SET content = NULL WHERE account_id = $1 AND event_id = $2",
    )
    .bind(account_id)
    .bind(&redaction_id)
    .execute(store.pool())
    .await
    .unwrap();
    for uri in [&path, &thumb] {
        let (status, _, _) = get_media_bytes(&app, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // A redacted older reaction must not hide a later active reference.
    insert_custom_reaction(&store, account_id, &room_id, &mxc).await;
    for uri in [&path, &thumb] {
        let (status, _, bytes) = get_media_bytes(&app, uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\nreaction-image");
    }
    assert_eq!(media.calls().len(), 2);
    assert_eq!(media.thumbnail_calls().len(), 2);
    for (bytes, expected_type) in [
        (b"\xff\xd8\xffjpeg".as_slice(), "image/jpeg"),
        (b"GIF89aimage".as_slice(), "image/gif"),
        (b"RIFFxxxxWEBPimage".as_slice(), "image/webp"),
        (
            b"<svg onload='alert(1)'>".as_slice(),
            "application/octet-stream",
        ),
        (
            b"<html>untrusted</html>".as_slice(),
            "application/octet-stream",
        ),
    ] {
        let proxy = Arc::new(ConfiguredMediaProxy::ok(bytes));
        let type_app = media_app(store.clone(), proxy);
        for uri in [&path, &thumb] {
            let (status, headers, body) = get_media_bytes(&type_app, uri, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers["content-type"], expected_type);
            assert_eq!(headers["x-content-type-options"], "nosniff");
            assert_eq!(body, bytes, "sniffing must rewind the resource");
            let (status, headers, body) = send_request(
                &type_app,
                "GET",
                uri,
                None,
                Some(&bearer()),
                Some(("range", "bytes=0-2")),
            )
            .await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(headers["content-type"], expected_type);
            assert_eq!(body, bytes[..3]);
        }
    }
    let user_id = store
        .get_account(account_id)
        .await
        .unwrap()
        .unwrap()
        .user_id;
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.member",
            state_key: &user_id,
            event_id: "$left:localhost",
            sender: &user_id,
            origin_ts: 1,
            content: Some(json!({ "membership": "leave" })),
        })
        .await
        .unwrap();
    let downloads = media.calls().len();
    let thumbnails = media.thumbnail_calls().len();
    for uri in [&path, &thumb] {
        let (status, _, _) = get_media_bytes(&app, uri, Some("*")).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "membership check precedes conditional cache hits"
        );
    }
    assert_eq!(media.calls().len(), downloads);
    assert_eq!(media.thumbnail_calls().len(), thumbnails);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(store.pool())
        .await
        .unwrap();
}

/// Shared body for `media_route_fails_closed_for_missing_and_redacted_metadata`
/// and `thumbnail_route_fails_closed_for_missing_and_redacted_metadata`: a
/// store miss, and a redacted event, must both `404` without the request ever
/// reaching the proxy. `path_suffix` distinguishes the full-media route
/// (`""`) from the thumbnail route (`"/thumbnail?width=64&height=64"`);
/// `calls_are_empty` reads whichever call log (`calls()`/`thumbnail_calls()`)
/// the route under test records to.
async fn assert_media_route_fails_closed(
    name_prefix: &str,
    path_suffix: &str,
    calls_are_empty: impl Fn(&ConfiguredMediaProxy) -> bool,
) {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@{name_prefix}-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!{name_prefix}-{}:localhost", Uuid::new_v4());
    let media = Arc::new(ConfiguredMediaProxy::ok(b"must not be returned"));
    let app = media_app(store.clone(), media.clone());

    let missing_mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    let missing_path = missing_mxc.trim_start_matches("mxc://");
    let (status, body) = get(
        &app,
        &format!("/v1/media/{account_id}/{missing_path}{path_suffix}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    assert!(calls_are_empty(&media), "store miss must not reach proxy");

    let redacted_mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    let target = insert_media_event(&store, account_id, &room_id, &redacted_mxc, None).await;
    let redaction_id = format!("$redact-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &redaction_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_001,
            event_type: "m.room.redaction",
            content: Some(json!({})),
            raw_event: json!({ "type": "m.room.redaction", "redacts": target }),
            megolm_session_id: None,
            redacts: Some(&target),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert redaction");

    let redacted_path = redacted_mxc.trim_start_matches("mxc://");
    let (status, body) = get(
        &app,
        &format!("/v1/media/{account_id}/{redacted_path}{path_suffix}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    assert!(
        calls_are_empty(&media),
        "redacted media must not reach proxy"
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_route_fails_closed_for_missing_and_redacted_metadata() {
    assert_media_route_fails_closed("media-closed", "", |media| media.calls().is_empty()).await;
}

/// Shared body for `media_route_preserves_forbidden_and_not_connected_statuses`
/// and `thumbnail_route_preserves_forbidden_and_not_connected_statuses`:
/// `Forbidden`/`NotConnected` proxy outcomes must map to `403`/`503`
/// respectively. `path_suffix` distinguishes the full-media route from the
/// thumbnail route, as in [`assert_media_route_fails_closed`].
async fn assert_media_route_preserves_error_statuses(name_prefix: &str, path_suffix: &str) {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@{name_prefix}-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!{name_prefix}-{}:localhost", Uuid::new_v4());
    let mxc_url = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    insert_media_event(&store, account_id, &room_id, &mxc_url, None).await;
    let media_path = mxc_url.trim_start_matches("mxc://");
    let uri = format!("/v1/media/{account_id}/{media_path}{path_suffix}");

    let forbidden = Arc::new(ConfiguredMediaProxy::failing(MediaOutcome::Forbidden(
        "media forbidden".to_owned(),
    )));
    let (status, body) = get(&media_app(store.clone(), forbidden), &uri).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden");

    let not_connected = Arc::new(ConfiguredMediaProxy::failing(MediaOutcome::NotConnected(
        "account unavailable".to_owned(),
    )));
    let (status, body) = get(&media_app(store.clone(), not_connected), &uri).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "service_unavailable");

    // An attachment that arrived intact and would not decrypt is neither a
    // homeserver failure nor a transient one. It used to be folded into the
    // `502`, which told a client to retry something that can only ever fail
    // the same way, and left "the bytes will not decrypt" indistinguishable
    // from "the homeserver is down" (issue #359).
    let undecryptable = Arc::new(ConfiguredMediaProxy::failing(MediaOutcome::Undecryptable(
        "Hash mismatch while decrypting".to_owned(),
    )));
    let (status, body) = get(&media_app(store.clone(), undecryptable), &uri).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "media_undecryptable");
    assert_ne!(status, StatusCode::BAD_GATEWAY);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_route_preserves_forbidden_and_not_connected_statuses() {
    assert_media_route_preserves_error_statuses("media-errors", "").await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn preview_media_after_entry_32_always_reaches_proxy_with_its_encryption_descriptor() {
    let store = store().await;
    let owner = store
        .upsert_account(
            &format!("@late-preview-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    for array in ["m.url_previews", "com.beeper.linkpreviews"] {
        for key in ["matrix:image:encrypted", "beeper:image:encryption"] {
            let id = Uuid::new_v4().simple().to_string();
            let mxc = format!("mxc://example.org/{id}");
            let descriptor = json!({"url":mxc,"v":"v2","key":{},"iv":"","hashes":{}});
            let mut card = json!({"og:image:type":"image/png"});
            card[key] = descriptor.clone();
            let mut cards = vec![json!({}); 32];
            cards.push(card);
            let mut content = json!({"msgtype":"m.text", "body":"https://example.org"});
            content[array] = json!(cards);
            store
                .upsert_event(&NewEvent {
                    event_id: &format!("$preview-{}", Uuid::new_v4()),
                    room_id: "!previews:localhost",
                    account_id: owner,
                    sender: "@other:localhost",
                    origin_ts: 1,
                    event_type: "m.room.message",
                    content: Some(content.clone()),
                    raw_event: json!({"type":"m.room.message","content":content}),
                    megolm_session_id: None,
                    redacts: None,
                    relates_to: None,
                    decrypted_body_text: None,
                })
                .await
                .unwrap();
            let media = Arc::new(ConfiguredMediaProxy::ok(b"decrypted preview"));
            let app = media_app(store.clone(), media.clone());
            let (status, _, bytes) =
                get_media_bytes(&app, &format!("/v1/media/{owner}/example.org/{id}"), None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(bytes, b"decrypted preview");
            assert_eq!(media.calls()[0].encrypted_file, Some(descriptor));
        }
    }
}

/// ADR 0132 section 8: an image an edit added lives only in the replacement's
/// `m.new_content`, behind a fallback whose previews are `[]`. The proxy finds
/// it there, with its encryption descriptor and type, until the edit or the
/// message it replaces is redacted.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn preview_media_added_by_an_edit_reaches_proxy_from_new_content() {
    let store = store().await;
    let owner = store
        .upsert_account(
            &format!("@edit-preview-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room = "!edit-previews:localhost";
    let insert =
        |event_id: String, content: Value, relates_to: Option<Value>, redacts: Option<String>| {
            let store = store.clone();
            async move {
                let event_type = if redacts.is_some() {
                    "m.room.redaction"
                } else {
                    "m.room.message"
                };
                store
                .upsert_event(&NewEvent {
                    event_id: &event_id,
                    room_id: room,
                    account_id: owner,
                    sender: "@me:localhost",
                    origin_ts: 1,
                    event_type,
                    content: Some(content.clone()),
                    raw_event: json!({"type": event_type, "content": content, "redacts": redacts}),
                    megolm_session_id: None,
                    redacts: redacts.as_deref(),
                    relates_to,
                    decrypted_body_text: None,
                })
                .await
                .unwrap();
            }
        };
    for (key, encrypted) in [("matrix:image:encrypted", true), ("og:image", false)] {
        for redact in [None, Some("edit"), Some("original")] {
            let id = Uuid::new_v4().simple().to_string();
            let mxc = format!("mxc://example.org/{id}");
            let descriptor = json!({"url":mxc,"v":"v2","key":{},"iv":"","hashes":{}});
            let mut card = json!({
                "matrix:matched_url": "https://example.org/",
                "og:image:type": "image/png",
            });
            card[key] = if encrypted {
                descriptor.clone()
            } else {
                json!(mxc)
            };
            let original = format!("$original-{}", Uuid::new_v4());
            let edit = format!("$edit-{}", Uuid::new_v4());
            insert(
                original.clone(),
                json!({"msgtype":"m.text","body":"https://example.org/"}),
                None,
                None,
            )
            .await;
            let relation = json!({"rel_type":"m.replace","event_id":original});
            insert(
                edit.clone(),
                json!({
                    "msgtype":"m.text",
                    "body":"* https://example.org/",
                    "m.url_previews": [],
                    "com.beeper.linkpreviews": [],
                    "m.new_content": {
                        "msgtype":"m.text",
                        "body":"https://example.org/",
                        "m.url_previews": [card],
                    },
                    "m.relates_to": relation,
                }),
                Some(relation.clone()),
                None,
            )
            .await;
            if let Some(target) = redact {
                let target = if target == "edit" {
                    edit.clone()
                } else {
                    original.clone()
                };
                insert(
                    format!("$redact-{}", Uuid::new_v4()),
                    json!({}),
                    None,
                    Some(target),
                )
                .await;
            }
            let media = Arc::new(ConfiguredMediaProxy::ok(b"preview bytes"));
            let app = media_app(store.clone(), media.clone());
            let (status, headers, bytes) =
                get_media_bytes(&app, &format!("/v1/media/{owner}/example.org/{id}"), None).await;
            if redact.is_some() {
                assert_eq!(status, StatusCode::NOT_FOUND, "{key} {redact:?}");
                assert!(media.calls().is_empty());
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{key}");
            assert_eq!(bytes, b"preview bytes");
            assert_eq!(headers["content-type"], "image/png");
            assert_eq!(
                media.calls()[0].encrypted_file,
                encrypted.then(|| descriptor.clone())
            );
        }
    }
}

/// Insert an event whose primary attachment is *encrypted* (`content.file`
/// carries the MXC url rather than the plain `content.url`), so
/// `encrypted_file_for_mxc` matches and the thumbnail route's `400` pre-check
/// fires.
async fn insert_encrypted_media_event(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    mxc_url: &str,
) -> String {
    let event_id = format!("$media-enc-{}:localhost", Uuid::new_v4());
    let content = json!({
        "msgtype": "m.image",
        "body": "image.png",
        "file": { "url": mxc_url, "key": {}, "iv": "", "hashes": {}, "v": "v2" },
        "info": { "mimetype": "image/png" }
    });
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: json!({ "type": "m.room.message", "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert encrypted media event");
    event_id
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thumbnail_route_rejects_encrypted_media_before_reaching_proxy() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@thumb-enc-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!thumb-enc-{}:localhost", Uuid::new_v4());
    let mxc_url = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    insert_encrypted_media_event(&store, account_id, &room_id, &mxc_url).await;
    let media = Arc::new(ConfiguredMediaProxy::ok(b"must not be returned"));
    let app = media_app(store.clone(), media.clone());

    let media_path = mxc_url.trim_start_matches("mxc://");
    let (status, body) = get(
        &app,
        &format!("/v1/media/{account_id}/{media_path}/thumbnail?width=64&height=64"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");
    assert!(
        media.thumbnail_calls().is_empty(),
        "encrypted media must never reach the proxy's thumbnail method"
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thumbnail_route_serves_bytes_and_sets_headers() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@thumb-ok-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!thumb-ok-{}:localhost", Uuid::new_v4());
    let mxc_url = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    insert_media_event(&store, account_id, &room_id, &mxc_url, Some("image/png")).await;
    let media = Arc::new(ConfiguredMediaProxy::ok(b"thumbnail bytes"));
    let app = media_app(store.clone(), media.clone());

    let media_path = mxc_url.trim_start_matches("mxc://");
    let (status, headers, bytes) = get_media_bytes(
        &app,
        &format!("/v1/media/{account_id}/{media_path}/thumbnail?width=64&height=64&method=crop"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"thumbnail bytes");
    assert_eq!(headers["content-type"], "image/png");

    let calls = media.thumbnail_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].mxc_url, mxc_url);
    // The requested 64x64 snaps up to the next standard bucket (96) — see
    // `routes::media::snap_thumbnail_dimension`.
    assert_eq!(calls[0].spec.width, 96);
    assert_eq!(calls[0].spec.height, 96);
    assert_eq!(
        calls[0].spec.method,
        axon_core::media::ThumbnailMethod::Crop
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thumbnail_route_conditional_get_short_circuits_before_fetch() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@thumb-304-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!thumb-304-{}:localhost", Uuid::new_v4());
    let mxc_url = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    insert_media_event(&store, account_id, &room_id, &mxc_url, None).await;
    let media = Arc::new(ConfiguredMediaProxy::ok(b"thumbnail bytes"));
    let app = media_app(store.clone(), media.clone());

    // The requested 64x64 snaps up to the next standard bucket (96) — see
    // `routes::media::snap_thumbnail_dimension` — so the etag must be
    // computed against the *snapped* spec to match what the handler resolves.
    let spec = axon_core::media::ThumbnailSpec {
        width: 96,
        height: 96,
        method: axon_core::media::ThumbnailMethod::Scale,
    };
    let etag = format!("\"{}\"", media.etag_thumbnail(&mxc_url, spec));

    let media_path = mxc_url.trim_start_matches("mxc://");
    let (status, _headers, bytes) = get_media_bytes(
        &app,
        &format!("/v1/media/{account_id}/{media_path}/thumbnail?width=64&height=64"),
        Some(&etag),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(bytes.is_empty());
    assert!(
        media.thumbnail_calls().is_empty(),
        "a matching If-None-Match must short-circuit before calling the proxy"
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thumbnail_route_fails_closed_for_missing_and_redacted_metadata() {
    assert_media_route_fails_closed("thumb-closed", "/thumbnail?width=64&height=64", |media| {
        media.thumbnail_calls().is_empty()
    })
    .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn thumbnail_route_preserves_forbidden_and_not_connected_statuses() {
    assert_media_route_preserves_error_statuses("thumb-errors", "/thumbnail?width=64&height=64")
        .await;
}

async fn insert_portal_state(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    state: &[(&str, &str, &str, i64)],
) {
    for &(id, event_type, key, timestamp) in state {
        store
            .upsert_event(&NewEvent {
                event_id: id,
                room_id,
                account_id,
                sender: "@bridge:localhost",
                origin_ts: timestamp,
                event_type,
                content: Some(json!({})),
                raw_event: json!({"type": event_type, "state_key": key, "content": {}}),
                megolm_session_id: None,
                redacts: None,
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn portal_history_display_order_paginates_in_both_directions() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@portal-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = "!portal:localhost";
    insert_portal_state(
        &store,
        account_id,
        room_id,
        &[
            ("$create", "m.room.create", "", 1_000),
            ("$name", "m.room.name", "", 1_100),
            ("$bridge", "m.bridge", "portal", 1_200),
            ("$legacy", "uk.half-shot.bridge", "portal", 1_300),
            ("$updated", "m.bridge", "portal", 1_700),
        ],
    )
    .await;
    let newest = insert_message(&store, account_id, room_id, 1_500, "live").await;
    // Matrix history may be discovered after newer events, and a batch can
    // contain multiple messages with the same timestamp.
    let older = insert_message(&store, account_id, room_id, 100, "imported first").await;
    let newer = insert_message(&store, account_id, room_id, 100, "imported second").await;
    let app = read_app(store.clone());
    let url = format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline");
    let ids = |response: &Value| {
        response["data"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["event_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let (status, legacy) = get(&app, &url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ids(&legacy),
        ["$updated", &newest, "$legacy", "$bridge", "$name", "$create", &newer, &older]
    );
    assert!(legacy["data"].get("portal_history").is_none());

    let mut page_url = format!("{url}?display_order=true&limit=3");
    let mut seen = Vec::new();
    loop {
        let (status, page) = get(&app, &page_url).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            page["data"]["portal_history"],
            json!({"created_ts": 1000, "bridge_ts": 1300})
        );
        seen.extend(ids(&page));
        let Some(cursor) = page["data"]["next_cursor"].as_str() else {
            break;
        };
        page_url = format!("{url}?display_order=true&limit=3&cursor={cursor}");
    }
    assert_eq!(
        seen,
        ["$updated", &newest, &newer, &older, "$legacy", "$bridge", "$name", "$create"]
    );

    let (status, page) = get(
        &app,
        &format!("{url}?display_order=true&limit=2&after_event_id=$legacy"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&page), [newer.as_str(), older.as_str()]);
    assert_eq!(page["data"]["events"][0]["origin_ts"], 100);
    assert!(page["data"]["next_cursor"].is_null());
    let (status, page) = get(&app, &format!("{url}?display_order=true&limit=1&at_ts=100")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&page), [newer.as_str()]);
    let (status, page) = get(&app, &format!("{url}?display_order=true&at_ts=99")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(ids(&page).is_empty());
    let (status, page) = get(
        &app,
        &format!("{url}?display_order=true&from_ts=99&limit=5"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&page), ["$updated", &newest, &newer, &older]);
    let cursor = page["data"]["next_cursor"].as_str().expect("older setup");
    let (status, setup) = get(&app, &format!("{url}?display_order=true&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&setup), ["$legacy", "$bridge", "$name", "$create"]);
    let (status, page) = get(
        &app,
        &format!("{url}?display_order=true&limit=1&at_ts=1300"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&page), [newer.as_str()]);

    let unknown = url.replace(room_id, "!unrelated:localhost");
    let (status, _) = get(
        &app,
        &format!("{unknown}?display_order=true&after_event_id=$legacy"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn portal_history_requires_an_announcement_near_creation() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@upgraded-portal-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = "!upgraded-portal:localhost";
    insert_portal_state(
        &store,
        account_id,
        room_id,
        &[
            ("$create", "m.room.create", "", 1_000),
            ("$upgrade", "m.bridge", "portal", 31_536_002_000),
        ],
    )
    .await;
    let imported = insert_message(&store, account_id, room_id, 100, "imported").await;
    let live = insert_message(&store, account_id, room_id, 3_000, "live").await;
    let app = read_app(store.clone());
    let url = format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline?display_order=true");
    let (status, before) = get(&app, &url).await;
    assert_eq!(status, StatusCode::OK);
    assert!(before["data"].get("portal_history").is_none());
    assert_eq!(before["data"]["events"][1]["event_id"], live.as_str());
    assert_eq!(before["data"]["events"][3]["event_id"], imported.as_str());

    insert_portal_state(
        &store,
        account_id,
        room_id,
        &[("$legacy", "uk.half-shot.bridge", "portal", 2_000)],
    )
    .await;
    let (status, after) = get(&app, &url).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        after["data"]["portal_history"],
        json!({"created_ts": 1000, "bridge_ts": 2000})
    );
    let ids: Vec<_> = after["data"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["event_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "$upgrade",
            live.as_str(),
            imported.as_str(),
            "$legacy",
            "$create"
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn read_api_end_to_end() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_user_id = format!("@http-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&account_user_id, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!http-{}:localhost", Uuid::new_v4());

    // Two messages; a name so the summary is populated.
    let e1 = insert_message(&store, account_id, &room_id, 1_000, "first").await;
    let e2 = insert_message(&store, account_id, &room_id, 2_000, "second").await;
    // A state event, used below to assert `state_key` is exposed on reads. Its
    // ts sits *below* both messages so it doesn't interleave with the message
    // pagination assertions — `room_timeline` includes state events, so a member
    // event between e1 and e2 would land in the limit-1 page 2 instead of e1.
    let member_event_id = format!("$member-{}:localhost", Uuid::new_v4());
    let member_content = json!({ "membership": "join", "displayname": "Alice" });
    // `unsigned.prev_content` here models a displayname change: `membership`
    // stays "join" in both old and new content, which is exactly the case
    // issue #31 needs `prev_content` to disambiguate from a real join.
    let member_prev_content = json!({ "membership": "join", "displayname": "Alice Prior" });
    store
        .upsert_event(&NewEvent {
            event_id: &member_event_id,
            room_id: &room_id,
            account_id,
            sender: "@jamie:localhost",
            origin_ts: 500,
            event_type: "m.room.member",
            content: Some(member_content.clone()),
            raw_event: json!({
                "type": "m.room.member",
                "state_key": "@alice:localhost",
                "content": member_content,
                "unsigned": { "prev_content": member_prev_content }
            }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert membership event");
    // `upsert_event` alone only lands the event in the timeline; the
    // `/members` endpoint reads the resolved `room_state` projection, which
    // needs its own write.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.member",
            state_key: "@alice:localhost",
            event_id: &member_event_id,
            sender: "@jamie:localhost",
            origin_ts: 500,
            content: Some(json!({ "membership": "join", "displayname": "Alice" })),
        })
        .await
        .expect("member state");
    store
        .upsert_room_state_for_local_user(
            &RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type: "m.room.member",
                state_key: &account_user_id,
                event_id: "$own-join:localhost",
                sender: &account_user_id,
                origin_ts: 1,
                content: Some(json!({
                    "membership": "join",
                    "avatar_url": "mxc://hs/own-avatar"
                })),
            },
            Some(&account_user_id),
        )
        .await
        .expect("local join");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$name:localhost",
            sender: "@alice:localhost",
            origin_ts: 1_500,
            content: Some(json!({ "name": "HTTP Room" })),
        })
        .await
        .expect("name");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.create",
            state_key: "",
            event_id: "$create:localhost",
            sender: "@alice:localhost",
            origin_ts: 1_600,
            content: Some(json!({ "type": "m.space" })),
        })
        .await
        .expect("create state");
    store
        .upsert_room_unread_counts(account_id, &room_id, RoomUnreadCounts::new(3, 1, 8))
        .await
        .expect("seed unread counts");
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: Some(&room_id),
            event_type: "m.tag",
            content: json!({ "tags": { "m.favourite": { "order": 0.25 } } }),
        })
        .await
        .expect("seed m.tag");
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: None,
            event_type: "m.direct",
            content: json!({ "@bob:localhost": [room_id] }),
        })
        .await
        .expect("seed m.direct");
    store
        .upsert_room_notification_modes(
            account_id,
            &[(
                room_id.clone(),
                axon_core::RoomListNotification {
                    setting: axon_core::RoomNotificationSetting::Default,
                    effective: Some(axon_core::RoomNotificationMode::MentionsAndKeywordsOnly),
                },
            )],
        )
        .await
        .expect("seed notification modes");

    // The read endpoints don't touch the live-event bus or the message sender;
    // throwaway instances satisfy `AppState`.
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let member_profiles = Arc::new(StubMemberProfiles::new(vec![axon_api::MemberProfile {
        user_id: "@alice:localhost".to_owned(),
        avatar_url: Some("mxc://hs/profile-alice".to_owned()),
    }]));
    let app = axon_api::router(
        AppState::new(
            store.clone(),
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(ConfiguredMediaProxy::ok(b"\x89PNG\r\n\x1a\nprofile")),
            None,
        )
        .with_member_profiles(member_profiles.clone()),
    );

    // GET /v1/rooms?account_id= — our room is present with its name + latest event.
    let (status, body) = get(&app, &format!("/v1/rooms?account_id={account_id}")).await;
    assert_eq!(status, StatusCode::OK);
    let rooms = body["data"].as_array().expect("data array");
    let room = rooms
        .iter()
        .find(|r| r["room_id"] == room_id.as_str())
        .expect("our room present");
    assert_eq!(room["name"], "HTTP Room");
    assert_eq!(room["last_activity_ts"], 2_000);
    assert_eq!(room["last_event_id"], e2.as_str());
    assert_eq!(room["account_id"], account_id.to_string());
    assert_eq!(room["account_user_id"], account_user_id);
    assert_eq!(room["room_type"], "m.space");
    assert_eq!(room["notification_count"], 3);
    assert_eq!(room["highlight_count"], 1);
    assert_eq!(room["unread_message_count"], 8);
    assert_eq!(room["is_direct"], true);
    assert_eq!(room["notification_mode"], "default");
    assert_eq!(room["effective_notification_mode"], "mentions_and_keywords");
    assert_eq!(
        room["tags"],
        json!([{ "name": "m.favourite", "order": 0.25 }])
    );
    // A read without `since` is the whole list, with a cursor for the next
    // one (ADR 0134).
    assert_eq!(body["full"], true);
    assert_eq!(body["removed"], json!([]));
    assert_eq!(body["total"], rooms.len());
    let list_cursor = body["cursor"].as_str().expect("cursor").to_owned();

    // Passing it back is a delta. The room was written moments ago, inside the
    // overlap, so it is repeated in full; the count is still the whole list's.
    let (status, delta) = get(
        &app,
        &format!("/v1/rooms?account_id={account_id}&since={list_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(delta["full"], false);
    assert_eq!(delta["total"], rooms.len());
    assert_eq!(delta["removed"], json!([]));
    let repeated = delta["data"]
        .as_array()
        .expect("data array")
        .iter()
        .find(|r| r["room_id"] == room_id.as_str())
        .expect("recent room repeated");
    assert_eq!(repeated, room, "a delta row is a complete RoomDto");
    assert!(delta["cursor"].as_str().is_some());

    // The cursor is bound to its `account_id` scope: passed back with no
    // `account_id`, or another one, it would miss that scope's older rooms,
    // so the read is answered in full.
    let (status, other_scope) = get(&app, &format!("/v1/rooms?since={list_cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other_scope["full"], true);
    let unscoped_cursor = other_scope["cursor"].as_str().expect("cursor").to_owned();
    let (status, other_scope) = get(
        &app,
        &format!("/v1/rooms?account_id={account_id}&since={unscoped_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other_scope["full"], true);
    let (status, same_scope) = get(&app, &format!("/v1/rooms?since={unscoped_cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(same_scope["full"], false);

    // A cursor this endpoint could not have written is a 400.
    for bad in [
        "not-a-cursor",
        "-1",
        "%2B123",
        "00123",
        "123.not-an-account",
    ] {
        let (status, err) = get(&app, &format!("/v1/rooms?since={bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "since={bad}");
        assert_eq!(err["error"]["code"], "bad_request");
    }

    // Timeline, page 1 (newest): limit 1 -> [e2] with a next_cursor.
    let base = format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline");
    let (status, page1) = get(&app, &format!("{base}?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let evs = page1["data"]["events"].as_array().expect("events");
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["event_id"], e2.as_str());
    assert_eq!(evs[0]["type"], "m.room.message");
    assert_eq!(evs[0]["body"], "second");
    let cursor = page1["data"]["next_cursor"].as_str().expect("next_cursor");

    // Page 2 via the cursor: [e1], and no overlap with page 1.
    let (status, page2) = get(&app, &format!("{base}?limit=1&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    let evs2 = page2["data"]["events"].as_array().expect("events");
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0]["event_id"], e1.as_str());

    // A malformed cursor is a 400 with a bad_request code.
    let (status, err) = get(&app, &format!("{base}?cursor=not-a-cursor")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    // cursor and at_ts are mutually exclusive: supplying both is a 400, not a
    // silent preference for one over the other.
    let (status, err) = get(&app, &format!("{base}?cursor={cursor}&at_ts=0")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    // A non-UUID account_id is a 400 in the *envelope* (not axum's plain-text
    // rejection): once in a query filter, once in a path segment.
    let (status, err) = get(&app, "/v1/rooms?account_id=12345").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    let (status, err) = get(&app, "/v1/accounts/12345/events/$x:localhost").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    // GET single event -> 200 with content.
    let (status, ev) = get(&app, &format!("/v1/accounts/{account_id}/events/{e1}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ev["data"]["event_id"], e1.as_str());
    assert_eq!(ev["data"]["body"], "first");
    assert_eq!(ev["data"]["state_key"], Value::Null);
    assert_eq!(ev["data"]["prev_content"], Value::Null);
    assert_eq!(ev["data"]["redacted"], false);

    let (status, member) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{member_event_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(member["data"]["state_key"], "@alice:localhost");
    assert_eq!(member["data"]["sender"], "@jamie:localhost");
    assert_eq!(member["data"]["prev_content"], member_prev_content);

    let profile_path = format!("/v1/media/{account_id}/hs/profile-alice");
    assert_eq!(
        get_media_bytes(&app, &profile_path, None).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, members) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/members"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let members = members["data"].as_array().expect("members");
    assert_eq!(members.len(), 2);
    let alice = members
        .iter()
        .find(|member| member["user_id"] == "@alice:localhost")
        .unwrap();
    assert_eq!(alice["avatar_url"], "mxc://hs/profile-alice");
    assert_eq!(
        member_profiles.calls(),
        vec![(room_id.clone(), vec!["@alice:localhost".to_owned()])]
    );
    let (status, headers, body) = get_media_bytes(&app, &profile_path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(body, b"\x89PNG\r\n\x1a\nprofile");

    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.member",
            state_key: "@alice:localhost",
            event_id: "$updated-member:localhost",
            sender: "@alice:localhost",
            origin_ts: 2_500,
            content: Some(json!({ "membership": "join", "displayname": "Alice" })),
        })
        .await
        .unwrap();
    assert_eq!(
        get_media_bytes(&app, &profile_path, Some("*")).await.0,
        StatusCode::NOT_FOUND,
        "a fallback observed for the previous member event cannot authorize a cache hit"
    );

    // Unknown event -> 404 with not_found code.
    let (status, err) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/$nope:localhost"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "not_found");

    // Clean up: delete the account, cascading to its events + room state, so the
    // seeded test rows don't leak into a real `/v1/rooms` against the same DB.
    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// ADR 0136 decision 2: a UTD's recorded reason is on the event read shape as
/// `{kind, withheld_code, verification_level}`, and `null` for a decrypted
/// event and for a UTD with no recorded reason.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn event_read_carries_utd_reason() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@utdr-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!utdr-{}:localhost", Uuid::new_v4());
    let plain = insert_message(&store, account_id, &room_id, 1_000, "hello").await;
    let mut utds = Vec::new();
    for ts in [2_000, 3_000] {
        let event_id = format!("$utd-{}:localhost", Uuid::new_v4());
        store
            .upsert_event(&NewEvent {
                event_id: &event_id,
                room_id: &room_id,
                account_id,
                sender: "@alice:localhost",
                origin_ts: ts,
                event_type: "m.room.encrypted",
                content: None,
                raw_event: json!({
                    "type": "m.room.encrypted",
                    "content": { "algorithm": "m.megolm.v1.aes-sha2", "session_id": "s" }
                }),
                megolm_session_id: Some("s"),
                redacts: None,
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .expect("insert UTD");
        utds.push(event_id);
    }
    store
        .record_utd_reasons(
            account_id,
            &[axon_store::UtdReasonUpdate {
                id: store
                    .get_event(account_id, &utds[0])
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                room_id: &room_id,
                event_id: &utds[0],
                reason: &axon_core::UtdReason::withheld("m.unverified"),
            }],
        )
        .await
        .expect("record reason");

    let app = read_app(store);
    let (status, ev) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{}", utds[0]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ev["data"]["utd_reason"],
        json!({ "kind": "withheld", "withheld_code": "m.unverified", "verification_level": null })
    );
    for event_id in [&utds[1], &plain] {
        let (status, ev) = get(
            &app,
            &format!("/v1/accounts/{account_id}/events/{event_id}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ev["data"]["utd_reason"], Value::Null, "{event_id}");
    }

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// The five room-state read endpoints added for issue #404 / ADR 0084: spaces
/// hierarchy (both directions), pinned messages, room info, and the upgrade
/// chain. Uses the plain [`read_app`] (no member-profile enrichment needed
/// here).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_read_endpoints() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@rsr-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;

    let space_id = format!("!space-{}:localhost", Uuid::new_v4());
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let parent_id = format!("!parent-{}:localhost", Uuid::new_v4());
    let successor_id = format!("!successor-{}:localhost", Uuid::new_v4());
    let predecessor_id = format!("!predecessor-{}:localhost", Uuid::new_v4());

    // `room_id` is a space-child of `space_id`, and has its own name/avatar so
    // the children read's enrichment has something to find.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &space_id,
            event_type: "m.space.child",
            state_key: &room_id,
            event_id: "$child:localhost",
            sender: "@alice:localhost",
            origin_ts: 1_000,
            content: Some(json!({ "via": ["hs.example.org"], "order": "a", "suggested": true })),
        })
        .await
        .expect("space child state");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$name:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "name": "Main Room" })),
        })
        .await
        .expect("name state");

    // `room_id`'s parent space, likewise named so the parents read's
    // enrichment has something to find.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.space.parent",
            state_key: &parent_id,
            event_id: "$parent:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "via": ["hs.example.org"], "canonical": true })),
        })
        .await
        .expect("space parent state");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &parent_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$parent-name:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "name": "Parent Space" })),
        })
        .await
        .expect("parent name state");

    // Two messages, pinned newest-first — the reverse of send order, so the
    // ordering assertion below can't pass by accident.
    let e1 = insert_message(&store, account_id, &room_id, 1_000, "first").await;
    let e2 = insert_message(&store, account_id, &room_id, 2_000, "second").await;
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.pinned_events",
            state_key: "",
            event_id: "$pinned:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "pinned": [e2, e1] })),
        })
        .await
        .expect("pinned state");

    // The four room-info singletons.
    for (event_type, content) in [
        ("m.room.join_rules", json!({ "join_rule": "invite" })),
        (
            "m.room.history_visibility",
            json!({ "history_visibility": "shared" }),
        ),
        (
            "m.room.guest_access",
            json!({ "guest_access": "forbidden" }),
        ),
        (
            "m.room.encryption",
            json!({ "algorithm": "m.megolm.v1.aes-sha2" }),
        ),
    ] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type,
                state_key: "",
                event_id: &format!("$info-{}:localhost", Uuid::new_v4()),
                sender: "@alice:localhost",
                origin_ts: 1,
                content: Some(content),
            })
            .await
            .expect("room info state");
    }

    // Tombstoned to `successor_id`, and itself an upgrade of `predecessor_id`.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.tombstone",
            state_key: "",
            event_id: "$tombstone:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "body": "upgraded", "replacement_room": successor_id })),
        })
        .await
        .expect("tombstone state");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.create",
            state_key: "",
            event_id: "$create:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "predecessor": { "room_id": predecessor_id } })),
        })
        .await
        .expect("create state");

    let app = read_app(store.clone());

    // GET .../space/children on the space -> one enriched child.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{space_id}/space/children"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let children = body["data"].as_array().expect("children array");
    assert_eq!(children.len(), 1);
    assert_eq!(children[0]["room_id"], room_id.as_str());
    assert_eq!(children[0]["order"], "a");
    assert_eq!(children[0]["suggested"], true);
    assert_eq!(children[0]["name"], "Main Room");

    // GET .../space/parents on the room -> one enriched parent.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/space/parents"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parents = body["data"].as_array().expect("parents array");
    assert_eq!(parents.len(), 1);
    assert_eq!(parents[0]["room_id"], parent_id.as_str());
    assert_eq!(parents[0]["canonical"], true);
    assert_eq!(parents[0]["name"], "Parent Space");

    // GET .../pinned -> [e2, e1], pinned-list order, hydrated content.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/pinned"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let pinned = body["data"].as_array().expect("pinned array");
    assert_eq!(pinned.len(), 2);
    assert_eq!(pinned[0]["event_id"], e2.as_str());
    assert_eq!(pinned[0]["body"], "second");
    assert_eq!(pinned[1]["event_id"], e1.as_str());
    assert_eq!(pinned[1]["body"], "first");

    store
        .set_room_member_counts(
            account_id,
            &room_id,
            axon_store::RoomMemberCounts {
                joined: 500,
                invited: 0,
                observed_at: 1234,
            },
        )
        .await
        .unwrap();

    // GET .../info -> the four bundled singletons.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/info"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["join_rule"], "invite");
    assert_eq!(
        body["data"]["member_counts"],
        json!({"joined":500,"invited":0,"observed_at":1234})
    );
    let (_, isolated) = get(
        &app,
        &format!("/v1/accounts/{}/rooms/{room_id}/info", Uuid::new_v4()),
    )
    .await;
    assert!(isolated["data"]["member_counts"].is_null());
    assert_eq!(body["data"]["history_visibility"], "shared");
    assert_eq!(body["data"]["guest_access"], "forbidden");
    assert_eq!(body["data"]["encryption_algorithm"], "m.megolm.v1.aes-sha2");

    // GET .../upgrade -> both directions.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/upgrade"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["tombstoned_to"], successor_id.as_str());
    assert_eq!(body["data"]["upgraded_from"], predecessor_id.as_str());

    // An unknown room reads as empty/all-null on every one of the five, not a 404.
    let unknown_room = format!("!unknown-{}:localhost", Uuid::new_v4());
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{unknown_room}/space/children"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].as_array().expect("empty children").is_empty());

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{unknown_room}/space/parents"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].as_array().expect("empty parents").is_empty());

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{unknown_room}/pinned"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].as_array().expect("empty pinned").is_empty());

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{unknown_room}/info"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["join_rule"], Value::Null);
    assert!(body["data"]["member_counts"].is_null());
    assert_eq!(body["data"]["encryption_algorithm"], Value::Null);

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{unknown_room}/upgrade"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["tombstoned_to"], Value::Null);
    assert_eq!(body["data"]["upgraded_from"], Value::Null);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// `GET …/space/hierarchy` (ADR 0128 decision 1): pages to the end with an
/// honest total, carries `parent_room_id` and `joined`, accepts `enrich`
/// without contacting anything, clamps `limit`, and rejects a malformed
/// cursor or one issued for another space or account.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn space_hierarchy_endpoint() {
    let store = store().await;
    let pool = store.pool().clone();
    let user_id = format!("@hier-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user_id, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let space_id = format!("!hier-space-{}:localhost", Uuid::new_v4());
    let other_space = format!("!hier-other-{}:localhost", Uuid::new_v4());
    let children: Vec<String> = (0..5)
        .map(|i| format!("!hier-child-{i}:localhost"))
        .collect();
    for (i, child) in children.iter().enumerate() {
        for space in [&space_id, &other_space] {
            store
                .upsert_room_state(&RoomStateUpsert {
                    account_id,
                    room_id: space,
                    event_type: "m.space.child",
                    state_key: child,
                    event_id: &format!("$hier-{}:localhost", Uuid::new_v4()),
                    sender: "@alice:localhost",
                    origin_ts: i as i64,
                    content: Some(json!({ "via": ["hs.example.org"], "suggested": i == 0 })),
                })
                .await
                .expect("space child state");
        }
    }
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &children[0],
            event_type: "m.room.member",
            state_key: &user_id,
            event_id: "$hier-member:localhost",
            sender: &user_id,
            origin_ts: 1,
            content: Some(json!({ "membership": "join" })),
        })
        .await
        .expect("membership");
    let app = read_app(store);
    let base = format!("/v1/accounts/{account_id}/rooms/{space_id}/space/hierarchy");

    let mut seen = Vec::new();
    let mut uri = format!("{base}?limit=2&enrich=true");
    let mut first_cursor = None;
    loop {
        let (status, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data = &body["data"];
        assert_eq!(data["room_id"], space_id.as_str());
        assert_eq!(data["total_children"], 5);
        for child in data["children"].as_array().expect("children") {
            assert_eq!(child["parent_room_id"], space_id.as_str());
            assert_eq!(child["via"], json!(["hs.example.org"]));
            seen.push(child.clone());
        }
        match data["next_cursor"].as_str() {
            Some(cursor) => {
                assert_eq!(data["children"].as_array().unwrap().len(), 2);
                first_cursor.get_or_insert_with(|| cursor.to_owned());
                uri = format!("{base}?limit=2&cursor={cursor}");
            }
            None => break,
        }
    }
    let ids: Vec<&str> = seen
        .iter()
        .map(|c| c["room_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, children.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(seen[0]["joined"], true);
    assert_eq!(seen[0]["suggested"], true);
    assert_eq!(seen[1]["joined"], false);
    assert_eq!(seen[1]["order"], Value::Null);

    // Out-of-range limits are clamped, not rejected.
    for (limit, expected) in [("0", 1), ("-3", 1), ("100000", 5)] {
        let (status, body) = get(&app, &format!("{base}?limit={limit}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["children"].as_array().unwrap().len(),
            expected,
            "limit {limit}"
        );
    }

    // A cursor is bound to its account and space.
    let cursor = first_cursor.expect("a cursor");
    let foreign = [
        format!("/v1/accounts/{account_id}/rooms/{other_space}/space/hierarchy?cursor={cursor}"),
        format!(
            "/v1/accounts/{}/rooms/{space_id}/space/hierarchy?cursor={cursor}",
            Uuid::new_v4()
        ),
        format!("{base}?cursor=not-a-cursor"),
        format!("{base}?cursor={}", "A".repeat(5000)),
    ];
    for uri in foreign {
        let (status, _) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }

    // The scope tag is not a secret, so a client can re-mint a correctly
    // scoped cursor around a position the store never issues. A NUL byte would
    // reach PostgreSQL as a text parameter and fail as a 500; it is a 400.
    {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let wire: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&cursor).expect("base64")).unwrap();
        let tampered = [
            ("r", json!("!a\0b:localhost")),
            ("r", json!(format!("!{}:localhost", "x".repeat(260)))),
            ("o", json!("a\0")),
            ("o", json!("x".repeat(51))),
            ("o", json!("é")),
        ];
        for (field, value) in tampered {
            let mut minted = wire.clone();
            minted[field] = value;
            let minted = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&minted).unwrap());
            let (status, _) = get(&app, &format!("{base}?cursor={minted}")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        }
    }

    // A NUL in the path would reach Postgres as a text parameter and fail as
    // a 500; it is a 400.
    let (status, _) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/!a%00b:localhost/space/hierarchy"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // An unknown space is an empty page, not a 404.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/!hier-unknown:localhost/space/hierarchy"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["children"].as_array().unwrap().is_empty());
    assert_eq!(body["data"]["next_cursor"], Value::Null);
    assert_eq!(body["data"]["total_children"], 0);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn accounts_read_api() {
    let store = store().await;
    let pool = store.pool().clone();

    // Three accounts in distinct lifecycle states. Unique user ids per run so the
    // assertions hold regardless of whatever else is in the shared test DB.
    let hs = "https://hs.example.org";
    let active_user = format!("@active-{}:localhost", Uuid::new_v4());
    let deactivated_user = format!("@deactivated-{}:localhost", Uuid::new_v4());
    let deleting_user = format!("@deleting-{}:localhost", Uuid::new_v4());

    let active = store
        .upsert_account(&active_user, hs)
        .await
        .expect("active");
    let deactivated = store
        .upsert_account(&deactivated_user, hs)
        .await
        .expect("deactivated");
    store
        .set_exclude_insecure_devices(deactivated.account_id, true)
        .await
        .expect("enable exclusion for retained account");
    for key in [[1; 32], [2; 32]] {
        store
            .record_account_verification(deactivated.account_id, false, Some(&key), false)
            .await
            .expect("record identity observation");
    }
    let deleting = store
        .upsert_account(&deleting_user, hs)
        .await
        .expect("deleting");
    let rejected_at = store
        .reject_account_session(deactivated.account_id)
        .await
        .expect("sign out")
        .expect("was active")
        .to_rfc3339();
    store
        .set_account_state(deleting.account_id, AccountState::Deleting)
        .await
        .expect("set deleting");

    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let app = axon_api::router(AppState::new(
        store.clone(),
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ));

    // GET /v1/accounts — the client-visible set: `active` and `deactivated` are
    // both listed (so a logged-out account is discoverable for re-login), but the
    // transient `deleting` teardown state is excluded.
    let (status, body) = get(&app, "/v1/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = body["data"].as_array().expect("data array");
    let find = |id: Uuid| rows.iter().find(|a| a["account_id"] == id.to_string());

    let active_row = find(active.account_id).expect("active listed");
    assert_eq!(active_row["state"], "active");
    // `verified` now surfaces the persisted column (ADR 0026): a freshly upserted
    // account is unverified until a recover/verify derives otherwise, so it reads
    // a concrete `false` rather than the old always-`null` stub.
    assert_eq!(active_row["verified"], false);
    assert_eq!(active_row["own_identity_changed"], false);
    // Present and null, never absent: absent means an older server.
    assert_eq!(active_row.get("session_rejected_at"), Some(&Value::Null));
    assert_eq!(active_row["exclude_insecure_devices"], false);
    assert_eq!(active_row["user_id"], active_user);
    assert_eq!(active_row["homeserver_url"], hs);
    // No `SyncStateProvider` was injected (this router uses the plain `new`
    // constructor), so every account reports the default (ADR 0030, issue #241).
    assert_eq!(active_row["sync_state"], "connecting");
    // No BackupStateProvider was injected, so every account reports the
    // deactivated-shaped unknown snapshot (ADR 0098).
    assert!(active_row["backup"]["exists_on_server"].is_null());
    assert_eq!(active_row["backup"]["this_device_uploading"], false);
    assert_eq!(active_row["backup"]["backup_state"], "unknown");
    assert_eq!(active_row["backup"]["recovery_state"], "unknown");
    // The token is never exposed, under any key.
    assert!(active_row.get("access_token").is_none());
    assert!(active_row.get("own_identity_master_key").is_none());
    assert!(active_row.get("access_token_encrypted").is_none());

    let deactivated_row = find(deactivated.account_id).expect("deactivated listed");
    assert_eq!(deactivated_row["state"], "deactivated");
    assert_eq!(deactivated_row["verified"], false);
    assert_eq!(deactivated_row["own_identity_changed"], true);
    assert_eq!(deactivated_row["session_rejected_at"], rejected_at);
    assert_eq!(deactivated_row["exclude_insecure_devices"], true);
    assert!(deactivated_row.get("own_identity_master_key").is_none());

    assert!(
        find(deleting.account_id).is_none(),
        "deleting account must not appear in the list"
    );

    // GET /v1/accounts/{id} — 200 for a known account, in whatever state. The
    // list omits `deleting`, but a by-id read is not filtered at all.
    let (status, one) = get(&app, &format!("/v1/accounts/{}", active.account_id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["data"]["account_id"], active.account_id.to_string());
    assert_eq!(one["data"]["state"], "active");

    let (status, deactivated_by_id) =
        get(&app, &format!("/v1/accounts/{}", deactivated.account_id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deactivated_by_id["data"]["state"], "deactivated");
    assert_eq!(deactivated_by_id["data"]["own_identity_changed"], true);
    assert_eq!(deactivated_by_id["data"]["exclude_insecure_devices"], true);

    // The `deleting` account is absent from the list but still readable by id —
    // the by-id read is unfiltered.
    let (status, deleting_by_id) =
        get(&app, &format!("/v1/accounts/{}", deleting.account_id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleting_by_id["data"]["state"], "deleting");

    // Unknown account id -> 404 with not_found code.
    let (status, err) = get(&app, &format!("/v1/accounts/{}", Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["error"]["code"], "not_found");

    // A non-UUID id -> 400 in the envelope (not axum's plain-text rejection).
    let (status, err) = get(&app, "/v1/accounts/not-a-uuid").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    for id in [
        active.account_id,
        deactivated.account_id,
        deleting.account_id,
    ] {
        sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
            .bind(id)
            .execute(&pool)
            .await
            .expect("cleanup");
    }
}

/// `AccountDto.sync_state` (ADR 0030, issue #241) reflects whatever the
/// injected `SyncStateProvider` reports, on every route that returns an
/// account — list, by-id, login, and logout.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accounts_sync_state_reflects_the_provider() {
    let store = store().await;
    let pool = store.pool().clone();

    let user_id = format!("@sync-state-{}:localhost", Uuid::new_v4());
    let account = store
        .upsert_account(&user_id, "https://hs.example.org")
        .await
        .expect("upsert");

    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let app = axon_api::router(
        AppState::new(
            store.clone(),
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(account.account_id)),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_sync_state(Arc::new(StubSyncState("ready"))),
    );

    let (status, one) = get(&app, &format!("/v1/accounts/{}", account.account_id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(one["data"]["sync_state"], "ready");

    let (status, list) = get(&app, "/v1/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = list["data"].as_array().expect("data array");
    let row = rows
        .iter()
        .find(|a| a["account_id"] == account.account_id.to_string())
        .expect("account listed");
    assert_eq!(row["sync_state"], "ready");

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// `AccountDto.media_upload_limit` (ADR 0143 section 6) is the injected
/// provider's answer on the by-id read and the list, with a `null`
/// `homeserver_max_bytes` when the homeserver's limit is unknown, and is
/// omitted when no limit is advertised.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn accounts_media_upload_limit_reflects_the_provider() {
    struct StubUploadLimit(Option<u64>);
    impl axon_api::UploadLimitProvider for StubUploadLimit {
        fn upload_limit(&self, _account_id: Uuid) -> Option<axon_api::UploadLimit> {
            Some(axon_api::UploadLimit::effective(100, self.0))
        }
    }

    let store = store().await;
    let pool = store.pool().clone();
    let user_id = format!("@upload-limit-{}:localhost", Uuid::new_v4());
    let account = store
        .upsert_account(&user_id, "https://hs.example.org")
        .await
        .expect("upsert");
    let app_with = |limit: Option<Arc<StubUploadLimit>>| {
        let (live, _rx) = tokio::sync::broadcast::channel(16);
        let state = AppState::new(
            store.clone(),
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(account.account_id)),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        );
        axon_api::router(match limit {
            Some(limit) => state.with_upload_limits(limit),
            None => state,
        })
    };
    let read = |app: axum::Router| async move {
        let (status, one) = get(&app, &format!("/v1/accounts/{}", account.account_id)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, list) = get(&app, "/v1/accounts").await;
        assert_eq!(status, StatusCode::OK);
        let row = list["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|a| a["account_id"] == account.account_id.to_string())
            .cloned()
            .expect("account listed");
        assert_eq!(
            one["data"].get("media_upload_limit"),
            row.get("media_upload_limit")
        );
        row.get("media_upload_limit").cloned()
    };

    assert_eq!(
        read(app_with(Some(Arc::new(StubUploadLimit(Some(40)))))).await,
        Some(json!({"max_bytes": 40, "homeserver_max_bytes": 40}))
    );
    assert_eq!(
        read(app_with(Some(Arc::new(StubUploadLimit(None))))).await,
        Some(json!({"max_bytes": 100, "homeserver_max_bytes": null})),
        "an unknown homeserver limit is null, not absent"
    );
    assert_eq!(read(app_with(None)).await, None, "no provider, no field");

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

// ---- Bearer-token auth gate (M7b) ----
//
// The gate is a single middleware layer over every `/v1/` route, so one route
// (login, backed by a stub that records calls) is representative: a missing or
// wrong token is rejected *before* the handler runs, and a read route is gated
// the same way.

#[tokio::test]
#[ignore = "requires Postgres"]
async fn auth_gate_rejects_missing_and_invalid_tokens_before_the_handler() {
    let store = store().await;
    let stub = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let app = lifecycle_app(store, stub.clone());
    let body = json!({
        "homeserver_url": "https://hs.example.org",
        "username": "@a:localhost",
        "password": "pw",
    });

    // No Authorization header → 401, and the lifecycle port is never invoked. A
    // missing credential gets the bare RFC 6750 `Bearer` challenge.
    let (status, headers, err) =
        request_parts(&app, "POST", "/v1/accounts/login", Some(body.clone()), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "unauthorized");
    assert_eq!(headers["www-authenticate"], "Bearer");

    // A wrong token → 401, still short-circuited before the handler. A present
    // but rejected token gets the `error="invalid_token"` challenge (§3.1).
    let (status, headers, err) = request_parts(
        &app,
        "POST",
        "/v1/accounts/login",
        Some(body),
        Some("Bearer not-the-test-token"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "unauthorized");
    assert_eq!(
        headers["www-authenticate"],
        "Bearer error=\"invalid_token\""
    );
    assert_eq!(err["error"]["message"], "The access token is invalid, expired, or revoked. Sign in again or ask the instance owner for a new token.");
    assert!(!err.to_string().contains("not-the-test-token"));

    assert!(
        stub.calls().is_empty(),
        "the auth gate must short-circuit before the lifecycle port"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn auth_gate_covers_read_routes_but_healthz_is_open() {
    let store = store().await;
    let app = lifecycle_app(store, Arc::new(StubLifecycle::ok(Uuid::nil())));

    // A plain read route is gated too: no token → 401 carrying the bearer challenge.
    let (status, headers, err) = request_parts(&app, "GET", "/v1/accounts", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "unauthorized");
    assert_eq!(headers["www-authenticate"], "Bearer");

    // The unversioned liveness probe carries no auth, so a monitor can reach it.
    let (status, _) = request(&app, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn matrix_oauth_qr_routes_are_authenticated_and_preserve_stage_fields() {
    let store = store().await;
    let flow_id = Uuid::new_v4();
    let service = Arc::new(StubMatrixOAuthQr::new(flow_id));
    let app = matrix_oauth_qr_app(store, service.clone());

    let (status, _) = request(
        &app,
        "POST",
        "/v1/accounts/login/qr",
        Some(json!({
            "expected_user_id": "@alice:example.org",
            "presentation": "display"
        })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(service.calls().is_empty(), "auth rejects before the port");

    let (status, body) = request(
        &app,
        "POST",
        "/v1/accounts/login/qr",
        Some(json!({
            "expected_user_id": "@alice:example.org",
            "presentation": "display"
        })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["stage"], "starting");
    assert_eq!(body["data"]["presentation"], "display");

    let (status, body) = get(&app, &format!("/v1/accounts/login/qr/{flow_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "qr_ready");
    assert_eq!(body["data"]["qr_code_data"], "opaque-qr");
    assert!(body["data"].get("check_code").is_none());

    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/login/qr/{flow_id}/scan"),
        Some(json!({ "qr_code_data": "opaque-qr" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "check_code_to_display");
    assert_eq!(body["data"]["check_code"], "42");
    assert!(body["data"].get("qr_code_data").is_none());

    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/login/qr/{flow_id}/check-code"),
        Some(json!({ "check_code": "42" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "waiting_for_authorization");
    assert_eq!(body["data"]["authorization_user_code"], "ABCD-EFGH");

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/v1/accounts/login/qr/{flow_id}"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    assert_eq!(
        service.calls(),
        ["create", "get", "scan", "check", "cancel"]
    );
}

/// ADR 0117: the browser sign-in routes are bearer-gated, return their own
/// DTO (no QR fields, link and code only while waiting), and map the port's
/// errors onto the documented statuses.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn matrix_oauth_browser_routes_are_authenticated_and_return_their_own_dto() {
    let store = store().await;
    let flow_id = Uuid::new_v4();
    let qr_flow_id = Uuid::new_v4();
    let service = Arc::new(StubMatrixOAuthBrowser::new(flow_id, qr_flow_id));
    let app = matrix_oauth_browser_app(store, service.clone());
    let create = |user: &str| json!({ "expected_user_id": user });

    for (method, path, body) in [
        (
            "POST",
            "/v1/accounts/login/browser".to_owned(),
            Some(create("@alice:example.org")),
        ),
        ("GET", format!("/v1/accounts/login/browser/{flow_id}"), None),
        (
            "DELETE",
            format!("/v1/accounts/login/browser/{flow_id}"),
            None,
        ),
    ] {
        let (status, _) = request(&app, method, &path, body, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert!(service.calls().is_empty(), "auth rejects before the port");

    let (status, body) = request(
        &app,
        "POST",
        "/v1/accounts/login/browser",
        Some(create("@alice:example.org")),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["flow_id"], flow_id.to_string());
    assert_eq!(body["data"]["expected_user_id"], "@alice:example.org");
    assert_eq!(body["data"]["stage"], "starting");
    for absent in [
        "verification_uri",
        "user_code",
        "account_id",
        "error_code",
        "presentation",
        "qr_code_data",
        "check_code",
        "authorization_user_code",
    ] {
        assert!(
            body["data"].get(absent).is_none(),
            "{absent} must be omitted"
        );
    }

    let (status, body) = get(&app, &format!("/v1/accounts/login/browser/{flow_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "waiting_for_authorization");
    assert_eq!(
        body["data"]["verification_uri"],
        "https://auth.example.org/link?code=WDJB-MJHT"
    );
    assert_eq!(body["data"]["user_code"], "WDJB-MJHT");

    // A flow the browser surface does not own is not found, for a read and
    // for a cancellation alike.
    let (status, _) = get(&app, &format!("/v1/accounts/login/browser/{qr_flow_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/v1/accounts/login/browser/{qr_flow_id}"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/v1/accounts/login/browser/{flow_id}"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);

    for (user, expected) in [
        ("@busy:example.org", StatusCode::CONFLICT),
        ("@full:example.org", StatusCode::TOO_MANY_REQUESTS),
        ("not-a-matrix-id", StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = request(
            &app,
            "POST",
            "/v1/accounts/login/browser",
            Some(create(user)),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, expected, "{user}");
    }
    assert_eq!(
        service.calls(),
        ["create", "get", "get", "cancel", "cancel", "create", "create", "create"]
    );

    // The request takes the user ID and nothing else: no presentation, and no
    // way to smuggle a credential in.
    let calls_before = service.calls().len();
    let (status, _) = request(
        &app,
        "POST",
        "/v1/accounts/login/browser",
        Some(json!({ "expected_user_id": "@alice:example.org", "presentation": "display" })),
        Some(&bearer()),
    )
    .await;
    assert!(
        status.is_client_error(),
        "unknown fields are refused: {status}"
    );
    assert_eq!(service.calls().len(), calls_before);

    // No input route exists: nothing is scanned and there is no check code.
    for suffix in ["scan", "check-code"] {
        let (status, _) = request(
            &app,
            "POST",
            &format!("/v1/accounts/login/browser/{flow_id}/{suffix}"),
            Some(json!({})),
            Some(&bearer()),
        )
        .await;
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "{suffix}: {status}"
        );
    }
    assert_eq!(service.calls().len(), calls_before);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn matrix_oauth_qr_grant_routes_are_account_scoped_and_preserve_stage_fields() {
    let store = store().await;
    let account_id = Uuid::new_v4();
    let flow_id = Uuid::new_v4();
    let service = Arc::new(StubMatrixOAuthQrGrant::new(account_id, flow_id));
    let app = matrix_oauth_qr_grant_app(store, service.clone());
    let base = format!("/v1/accounts/{account_id}/login-grants/qr");

    let (status, _) = request(
        &app,
        "POST",
        &base,
        Some(json!({ "presentation": "display" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(service.calls().is_empty(), "auth rejects before the port");

    let (status, body) = request(
        &app,
        "POST",
        &base,
        Some(json!({ "presentation": "display", "approve": true })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");
    assert!(
        service.calls().is_empty(),
        "invalid JSON rejects before the port"
    );

    let oversized_create = "A".repeat(11 * 1024);
    let (status, _) = request(
        &app,
        "POST",
        &base,
        Some(json!({
            "presentation": "display",
            "padding": oversized_create,
        })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        service.calls().is_empty(),
        "oversized create body rejects before the port"
    );

    let oversized = "A".repeat(11 * 1024);
    let (status, _) = request(
        &app,
        "POST",
        &format!("{base}/{flow_id}/scan"),
        Some(json!({ "qr_code_data": oversized })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        service.calls().is_empty(),
        "oversized body rejects before the port"
    );

    let other_account = Uuid::new_v4();
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{other_account}/login-grants/qr/{flow_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/v1/accounts/{other_account}/login-grants/qr/{flow_id}"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    assert!(
        service.calls().is_empty(),
        "unknown cancellation is idempotent"
    );

    let (status, body) = request(
        &app,
        "POST",
        &base,
        Some(json!({ "presentation": "display" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["account_id"], account_id.to_string());
    assert_eq!(body["data"]["stage"], "starting");

    let (status, body) = get(&app, &format!("{base}/{flow_id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "qr_ready");
    assert_eq!(body["data"]["qr_code_data"], "opaque-grant-qr");
    assert!(body["data"].get("check_code").is_none());

    let (status, body) = request(
        &app,
        "POST",
        &format!("{base}/{flow_id}/scan"),
        Some(json!({ "qr_code_data": "opaque-grant-qr" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "check_code_to_display");
    assert_eq!(body["data"]["check_code"], "42");
    assert!(body["data"].get("qr_code_data").is_none());

    let (status, body) = request(
        &app,
        "POST",
        &format!("{base}/{flow_id}/check-code"),
        Some(json!({ "check_code": "42" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["stage"], "waiting_for_authorization");
    assert_eq!(
        body["data"]["verification_uri"],
        "https://auth.example.org/device"
    );
    assert!(body["data"].get("authorization_user_code").is_none());

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("{base}/{flow_id}"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    assert_eq!(
        service.calls(),
        ["create", "get", "scan", "check", "cancel"]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn browser_fallback_serves_html_for_root_and_non_api_misses() {
    let store = store().await;
    // Switched off, so the page is the same whether or not this build carries
    // a web client (`embed-web`, ADR 0116).
    let app = axon_api::router(read_state(store).with_web_client(false));

    for uri in ["/", "/not-a-route"] {
        let (status, headers, body) = request_text_parts(&app, "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert!(body.contains("Axon"), "uri: {uri}");
        assert!(
            body.contains("self-hosted Matrix agent and API server"),
            "uri: {uri}"
        );
        assert!(
            body.contains("No web interface is served at this address"),
            "uri: {uri}"
        );
        assert!(body.contains("axon-tui"), "uri: {uri}");
        assert!(body.contains("/healthz"), "uri: {uri}");
        assert!(body.contains("/v1/"), "uri: {uri}");
    }
}

const WEB_INDEX: &[u8] = b"<!doctype html><title>fixture web client</title>";
const WEB_CHUNK: &[u8] = b"export const fixture = 1";
const WEB_FILES: &[(&str, &[u8])] = &[
    ("/index.html", WEB_INDEX),
    ("/assets/app-1a2b.js", WEB_CHUNK),
];
static WEB_BUNDLE: std::sync::LazyLock<axon_api::WebBundle> =
    std::sync::LazyLock::new(|| axon_api::WebBundle::new(WEB_FILES).expect("has an index.html"));

/// ADR 0116 through the real router: the web client owns every path that is
/// not a route, and no path that is one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn web_client_is_served_from_the_fallback_and_nowhere_else() {
    let store = store().await;
    let app = axon_api::router(read_state(store).with_web_client_bundle(&WEB_BUNDLE));

    for uri in ["/", "/rooms/abc", "/oauth/callback"] {
        let (status, headers, bytes) = send_request(&app, "GET", uri, None, None, None).await;
        assert_eq!(status, StatusCode::OK, "uri: {uri}");
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(headers["cache-control"], "no-cache", "uri: {uri}");
        assert_eq!(bytes, WEB_INDEX, "uri: {uri}");
    }

    let (status, headers, bytes) =
        send_request(&app, "GET", "/assets/app-1a2b.js", None, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers["cache-control"],
        "public, max-age=31536000, immutable"
    );
    assert_eq!(bytes, WEB_CHUNK);

    // The ADR 0087 trap: a chunk this build does not have is a 404, not HTML.
    let (status, headers, bytes) =
        send_request(&app, "GET", "/assets/app-9z9z.js", None, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers["cache-control"], "no-store");
    assert_ne!(bytes, WEB_INDEX);

    // Routes are matched first, so the API and the probe are untouched.
    let (status, body) = request(&app, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    let (status, _, err) = request_parts(&app, "GET", "/v1/not-a-route", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "unauthorized");
    let (status, body) = request(&app, "GET", "/v1/not-a-route", None, Some(&bearer())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

/// `[server] web_client = false` wins over a bundle being present.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn web_client_switched_off_serves_the_informational_page() {
    let store = store().await;
    let state = read_state(store)
        .with_web_client_bundle(&WEB_BUNDLE)
        .with_web_client(false);
    let app = axon_api::router(state);

    let (status, _, body) = request_text_parts(&app, "GET", "/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No web interface is served at this address"));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unknown_v1_paths_stay_in_the_api_boundary() {
    let store = store().await;
    let app = read_app(store);

    let (status, headers, err) = request_parts(&app, "GET", "/v1/not-a-route", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(err["error"]["code"], "unauthorized");
    assert_eq!(headers["www-authenticate"], "Bearer");

    let (status, body) = request(&app, "GET", "/v1/not-a-route", None, Some(&bearer())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    assert_eq!(body["error"]["message"], "route not found");
}

/// Issue #86: JSON (and HTML) compress when the client asks; identity when it
/// does not. `/healthz` stays uncompressed because it is under the 32-byte
/// floor. Media is covered separately below.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn json_and_html_compress_when_the_client_asks() {
    let store = store().await;
    let app = read_app(store);

    let (status, headers, bytes) = send_request(
        &app,
        "GET",
        "/v1/status",
        None,
        Some(&bearer()),
        Some(("accept-encoding", "gzip")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "gzip");
    assert!(
        serde_json::from_slice::<Value>(&bytes).is_err(),
        "gzip body must not parse as JSON"
    );

    let (status, headers, bytes) = send_request(
        &app,
        "GET",
        "/v1/status",
        None,
        Some(&bearer()),
        Some(("accept-encoding", "br")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "br");
    assert!(serde_json::from_slice::<Value>(&bytes).is_err());

    // No Accept-Encoding: identity, which is what the TUI's reqwest sends.
    let (status, headers, json) =
        request_parts(&app, "GET", "/v1/status", None, Some(&bearer())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers.get("content-encoding").is_none(),
        "identity response must not set Content-Encoding, got {headers:?}"
    );
    assert!(
        json.get("data").is_some(),
        "identity body is the JSON envelope"
    );

    let (status, headers, bytes) = send_request(
        &app,
        "GET",
        "/",
        None,
        None,
        Some(("accept-encoding", "gzip")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "gzip");
    assert!(
        !bytes.starts_with(b"<!doctype html>"),
        "gzip body must not be the raw HTML"
    );

    // Tiny JSON: DefaultPredicate's 32-byte floor. `{"status":"ok"}` is 16 bytes.
    let (status, headers, bytes) = send_request(
        &app,
        "GET",
        "/healthz",
        None,
        None,
        Some(("accept-encoding", "gzip")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-encoding").is_none());
    assert_eq!(bytes, br#"{"status":"ok"}"#);
}

/// Video and audio take the streamed path and answer a download still in
/// flight by ADR 0139 section 3; images keep the buffered one.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn video_and_audio_are_served_while_they_download() {
    const DATA: &[u8] = b"0123456789abcdef";
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@stream-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!stream-{}:localhost", Uuid::new_v4());
    let uri_for = |mxc: &str| {
        format!(
            "/v1/media/{account_id}/{}",
            mxc.trim_start_matches("mxc://")
        )
    };
    let mut uris = std::collections::HashMap::new();
    for mimetype in ["video/mp4", "audio/ogg", "image/png"] {
        let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
        insert_media_event(&store, account_id, &room_id, &mxc, Some(mimetype)).await;
        uris.insert(mimetype, uri_for(&mxc));
    }
    let video = uris["video/mp4"].clone();
    let growing = |declared, learned, fails| GrowingOutcome {
        data: DATA.to_vec(),
        declared,
        learned,
        fails,
    };
    let fetch = |proxy: ConfiguredMediaProxy, uri: String, range: Option<&'static str>| {
        let store = store.clone();
        async move {
            let proxy = Arc::new(proxy);
            let app = media_app(store, proxy.clone());
            let response = send_request(
                &app,
                "GET",
                &uri,
                None,
                Some(&bearer()),
                range.map(|range| ("range", range)),
            )
            .await;
            (response, proxy)
        }
    };

    // Only video and audio stream.
    for (mimetype, streamed) in [("video/mp4", 1), ("audio/ogg", 1), ("image/png", 0)] {
        let ((status, _, _), proxy) =
            fetch(ConfiguredMediaProxy::ok(DATA), uris[mimetype].clone(), None).await;
        assert_eq!(status, StatusCode::OK, "{mimetype}");
        assert_eq!(proxy.stream_calls().len(), streamed, "{mimetype}");
    }

    // A declared length answers exactly as a complete object would.
    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::growing(growing(true, false, false)),
        video.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "16");
    assert_eq!(headers["accept-ranges"], "bytes");
    assert_eq!(headers["content-type"], "video/mp4");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(body, DATA);

    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::growing(growing(true, false, false)),
        video.clone(),
        Some("bytes=2-5"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 2-5/16");
    assert_eq!(headers["content-length"], "4");
    assert_eq!(body, b"2345");

    let ((status, headers, _), _) = fetch(
        ConfiguredMediaProxy::growing(growing(true, false, false)),
        video.clone(),
        Some("bytes=100-"),
    )
    .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(headers["content-range"], "bytes */16");

    // No declared length and no `Range`: a chunked 200 that offers no ranges.
    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::growing(growing(false, false, false)),
        video.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-length").is_none(), "{headers:?}");
    assert!(headers.get("accept-ranges").is_none(), "{headers:?}");
    assert_eq!(body, DATA);

    // With `Range`, the request waits for the length, so its 206 carries a
    // known total...
    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::growing(growing(false, true, false)),
        video.clone(),
        Some("bytes=-4"),
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], "bytes 12-15/16");
    assert_eq!(body, b"cdef");

    // ...or, when the wait runs out, gets the whole body ignoring the range.
    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::growing(growing(false, false, false)),
        video.clone(),
        Some("bytes=2-5"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-range").is_none(), "{headers:?}");
    assert!(headers.get("accept-ranges").is_none(), "{headers:?}");
    assert_eq!(body, DATA);

    // A download that fails while the request waits reports its failure.
    let ((status, _, _), _) = fetch(
        ConfiguredMediaProxy::growing(growing(false, false, true)),
        video.clone(),
        Some("bytes=0-"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // A stream that cannot start yet is a retryable 503 that names a wait.
    let ((status, headers, body), _) = fetch(
        ConfiguredMediaProxy::failing(MediaOutcome::Busy("no stream slot".to_owned())),
        video.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers.get("retry-after").unwrap(), "5");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "service_unavailable");

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// A body large enough to clear the 32-byte compression floor, so a miss of
/// the media predicate would actually encode and fail the assertion.
const MEDIA_PAYLOAD: &[u8] = &[0xA5; 64];

async fn assert_media_stays_uncompressed(mimetype: &str, served_content_type: &str) {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@cmp-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!cmp-{}:localhost", Uuid::new_v4());
    let mxc_url = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    insert_media_event(&store, account_id, &room_id, &mxc_url, Some(mimetype)).await;
    let media = Arc::new(ConfiguredMediaProxy::ok(MEDIA_PAYLOAD));
    let app = media_app(store.clone(), media);

    let media_path = mxc_url.trim_start_matches("mxc://");
    let (status, headers, bytes) = send_request(
        &app,
        "GET",
        &format!("/v1/media/{account_id}/{media_path}"),
        None,
        Some(&bearer()),
        Some(("accept-encoding", "gzip")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "mimetype {mimetype}");
    assert_eq!(
        headers["content-type"], served_content_type,
        "mimetype {mimetype}"
    );
    assert!(
        headers.get("content-encoding").is_none(),
        "media must not be re-encoded (mimetype {mimetype}), headers {headers:?}"
    );
    assert_eq!(bytes, MEDIA_PAYLOAD, "mimetype {mimetype}");

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_is_not_recompressed() {
    // DefaultPredicate already skips `image/*`. The extra predicate covers
    // audio/video and the octet-stream fallback for anything not inline-safe.
    assert_media_stays_uncompressed("image/png", "image/png").await;
    assert_media_stays_uncompressed("audio/mpeg", "audio/mpeg").await;
    assert_media_stays_uncompressed("video/mp4", "video/mp4").await;
    assert_media_stays_uncompressed("application/pdf", "application/octet-stream").await;
}

// ---- Lifecycle: login / logout / delete / recover ----

#[tokio::test]
#[ignore = "requires Postgres"]
async fn login_succeeds_routes_to_port_and_envelopes_account() {
    let store = store().await;
    let pool = store.pool().clone();

    // Seed the account the stub will "log in" — the handler reads it back by id to
    // build the response, so it must exist. Unique id keeps the shared DB clean.
    let hs = "https://hs.example.org";
    let user = format!("@login-{}:localhost", Uuid::new_v4());
    let account = store.upsert_account(&user, hs).await.expect("seed");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    let (status, body) = request(
        &app,
        "POST",
        "/v1/accounts/login",
        Some(json!({ "homeserver_url": hs, "username": user, "password": "hunter2" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["account_id"], account.account_id.to_string());
    assert_eq!(body["data"]["user_id"], user);
    // The password is never echoed back in the account view.
    assert!(body["data"].get("password").is_none());

    // The handler passed the decoded request straight through to the port.
    assert_eq!(
        stub.calls(),
        vec![LoginCall {
            homeserver_url: Some(hs.to_owned()),
            username: user.clone(),
            password: "hunter2".to_owned(),
        }]
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn login_without_homeserver_url_forwards_none_for_discovery() {
    let store = store().await;
    let pool = store.pool().clone();

    let user = format!("@discover-{}:localhost", Uuid::new_v4());
    let account = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("seed");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    // No `homeserver_url` in the body: the handler must accept the request and
    // forward `None` so the lifecycle backend performs discovery.
    let (status, body) = request(
        &app,
        "POST",
        "/v1/accounts/login",
        Some(json!({ "username": user, "password": "hunter2" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["account_id"], account.account_id.to_string());
    assert_eq!(
        stub.calls(),
        vec![LoginCall {
            homeserver_url: None,
            username: user.clone(),
            password: "hunter2".to_owned(),
        }]
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn login_malformed_body_is_enveloped_400_and_skips_port() {
    let store = store().await;
    let stub = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let app = lifecycle_app(store, stub.clone());

    // Missing the required `password` field → JSON decode failure, but only after
    // the auth gate has admitted the request.
    let (status, err) = request(
        &app,
        "POST",
        "/v1/accounts/login",
        Some(json!({ "homeserver_url": "https://hs.example.org", "username": "@a:localhost" })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");
    assert!(stub.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn login_error_maps_to_status() {
    let store = store().await;
    let body = json!({
        "homeserver_url": "https://hs.example.org",
        "username": "@a:localhost",
        "password": "pw",
    });

    let cases = [
        (
            LoginOutcome::InvalidRequest("bad".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            LoginOutcome::AuthFailed("nope".into()),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        (
            LoginOutcome::Conflict("already".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            LoginOutcome::Upstream("hs down".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            LoginOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(store.clone(), Arc::new(StubLifecycle::failing(outcome)));
        let (status, err) = request(
            &app,
            "POST",
            "/v1/accounts/login",
            Some(body.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn import_token_succeeds_routes_to_port_and_envelopes_account() {
    let store = store().await;
    let pool = store.pool().clone();

    // Seed the account the stub will "import" — the handler reads it back by id
    // to build the response, so it must exist.
    let hs = "https://hs.example.org";
    let user = format!("@import-{}:localhost", Uuid::new_v4());
    let account = store.upsert_account(&user, hs).await.expect("seed");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    let (status, body) = request(
        &app,
        "POST",
        "/v1/accounts/import",
        Some(json!({
            "homeserver_url": hs,
            "username": user,
            "access_token": "syt_abc123",
            "device_id": "IMPORTEDDEV",
        })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["account_id"], account.account_id.to_string());
    assert_eq!(body["data"]["user_id"], user);
    // The token is never echoed back in the account view.
    assert!(body["data"].get("access_token").is_none());

    // The handler passed the decoded request straight through to the port.
    assert_eq!(
        stub.import_token_calls(),
        vec![ImportTokenCall {
            homeserver_url: hs.to_owned(),
            username: user.clone(),
            access_token: "syt_abc123".to_owned(),
            device_id: "IMPORTEDDEV".to_owned(),
        }]
    );
    // The regular login port is untouched by the import route.
    assert!(stub.calls().is_empty());

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn import_token_malformed_body_is_enveloped_400_and_skips_port() {
    let store = store().await;
    let stub = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let app = lifecycle_app(store, stub.clone());

    // Missing the required `device_id` field → JSON decode failure, but only
    // after the auth gate has admitted the request.
    let (status, err) = request(
        &app,
        "POST",
        "/v1/accounts/import",
        Some(json!({
            "homeserver_url": "https://hs.example.org",
            "username": "@a:localhost",
            "access_token": "syt_abc123",
        })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");
    assert!(stub.import_token_calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn import_token_error_maps_to_status() {
    let store = store().await;
    let body = json!({
        "homeserver_url": "https://hs.example.org",
        "username": "@a:localhost",
        "access_token": "syt_abc123",
        "device_id": "IMPORTEDDEV",
    });

    let cases = [
        (
            LoginOutcome::InvalidRequest("bad".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            LoginOutcome::AuthFailed("token mismatch".into()),
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        (
            LoginOutcome::Conflict("already".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            LoginOutcome::Upstream("hs down".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            LoginOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::import_token_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "POST",
            "/v1/accounts/import",
            Some(body.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_succeeds_and_envelopes_deactivated_account() {
    let store = store().await;
    let pool = store.pool().clone();

    // Seed the account already `deactivated` to mirror the post-logout row the
    // handler reads back (the stubbed port doesn't touch the DB — the real
    // transition is covered by the axon-sync lifecycle tests).
    let hs = "https://hs.example.org";
    let user = format!("@logout-{}:localhost", Uuid::new_v4());
    let account = store.upsert_account(&user, hs).await.expect("seed");
    store
        .set_account_state(account.account_id, AccountState::Deactivated)
        .await
        .expect("deactivate");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{}/logout", account.account_id),
        None,
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["account_id"], account.account_id.to_string());
    assert_eq!(body["data"]["state"], "deactivated");
    // The handler routed the id straight through to the port.
    assert_eq!(stub.logout_calls(), vec![account.account_id]);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_error_maps_to_status() {
    let store = store().await;
    let id = Uuid::new_v4();

    let cases = [
        (
            LogoutOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            LogoutOutcome::Conflict("deleting".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            LogoutOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::logout_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "POST",
            &format!("/v1/accounts/{id}/logout"),
            None,
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delete_succeeds_with_204_and_routes_to_port() {
    let store = store().await;
    let stub = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let app = lifecycle_app(store, stub.clone());

    let id = Uuid::new_v4();
    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/v1/accounts/{id}"),
        None,
        Some(&bearer()),
    )
    .await;

    // 204 No Content — the resource is gone, nothing to return.
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    // The handler routed the id straight through to the port.
    assert_eq!(stub.delete_calls(), vec![id]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delete_error_maps_to_status() {
    let store = store().await;
    let id = Uuid::new_v4();

    let cases = [
        (
            DeleteOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            DeleteOutcome::Conflict("draining".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            DeleteOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::delete_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "DELETE",
            &format!("/v1/accounts/{id}"),
            None,
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn recover_succeeds_and_envelopes_account_with_verified() {
    let store = store().await;
    let pool = store.pool().clone();

    // Seed the account `active` (recover requires it) and mark it verified to
    // mirror the post-recover row the handler reads back — the stubbed port
    // doesn't touch the DB, so the real cross-signing + flag write are covered by
    // the axon-sync lifecycle tests; here we assert the read-back is enveloped.
    let hs = "https://hs.example.org";
    let user = format!("@recover-{}:localhost", Uuid::new_v4());
    let account = store.upsert_account(&user, hs).await.expect("seed");
    store
        .set_account_verified(account.account_id, true)
        .await
        .expect("verify");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    let (status, resp) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{}/recover", account.account_id),
        Some(json!({ "recovery_key": "EsTc SomeRecoveryKey" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["data"]["account_id"], account.account_id.to_string());
    assert_eq!(resp["data"]["verified"], true);
    // Flatten keeps account fields at the top level; honesty siblings are additive.
    assert_eq!(resp["data"]["backup_action"], "joined");
    assert_eq!(resp["data"]["redecrypt"]["selected"], 0);
    assert_eq!(resp["data"]["redecrypt"]["timed_out"], false);
    assert_eq!(resp["data"]["backup"]["this_device_uploading"], false);
    assert_eq!(resp["data"]["backup"]["backup_state"], "unknown");
    assert!(resp["data"]["backup"]["exists_on_server"].is_null());
    // The handler forwarded the id + recovery key straight to the port.
    assert_eq!(
        stub.recover_calls(),
        vec![(account.account_id, "EsTc SomeRecoveryKey".to_string())]
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn recover_malformed_body_is_enveloped_400_and_skips_port() {
    let store = store().await;
    let stub = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let app = lifecycle_app(store, stub.clone());

    // A valid token so the request reaches body decoding (missing `recovery_key`),
    // proving the 400 is decode-side, not the auth gate.
    let (status, _) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{}/recover", Uuid::new_v4()),
        Some(json!({})),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(stub.recover_calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn recover_error_maps_to_status() {
    let store = store().await;
    let id = Uuid::new_v4();
    let body = json!({ "recovery_key": "k" });

    let cases = [
        (
            RecoverOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            RecoverOutcome::Conflict("not active".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            RecoverOutcome::BadRequest("bad key".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            RecoverOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::recover_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "POST",
            &format!("/v1/accounts/{id}/recover"),
            Some(body.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enable_backup_succeeds_and_envelopes_flatten() {
    let store = store().await;
    let pool = store.pool().clone();
    let hs = "https://hs.example.org";
    let user = format!("@backup-enable-{}:localhost", Uuid::new_v4());
    let account = store.upsert_account(&user, hs).await.expect("seed");
    store
        .set_account_verified(account.account_id, true)
        .await
        .expect("verify");

    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store.clone(), stub.clone());

    let (status, resp) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{}/backup/enable", account.account_id),
        Some(json!({ "recovery_key": "EsTc SomeRecoveryKey" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["data"]["account_id"], account.account_id.to_string());
    assert_eq!(resp["data"]["verified"], true);
    assert_eq!(resp["data"]["backup_action"], "joined");
    assert_eq!(
        stub.enable_backup_calls(),
        vec![(account.account_id, Some("EsTc SomeRecoveryKey".to_string()))]
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enable_backup_omit_key_is_kick_only() {
    let store = store().await;
    let pool = store.pool().clone();
    let user = format!("@backup-kick-{}:localhost", Uuid::new_v4());
    let account = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("seed");
    let stub = Arc::new(StubLifecycle::ok(account.account_id));
    let app = lifecycle_app(store, stub.clone());

    let (status, _) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{}/backup/enable", account.account_id),
        Some(json!({})),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stub.enable_backup_calls(), vec![(account.account_id, None)]);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account.account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enable_backup_error_maps_to_status() {
    let store = store().await;
    let id = Uuid::new_v4();
    let body = json!({ "recovery_key": "k" });

    let cases = [
        (
            RecoverOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            RecoverOutcome::Conflict("exists".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            RecoverOutcome::BadRequest("need key".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            RecoverOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::enable_backup_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "POST",
            &format!("/v1/accounts/{id}/backup/enable"),
            Some(body.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn redecrypt_utds_succeeds_and_envelopes_counts() {
    let store = store().await;
    let id = Uuid::new_v4();
    let stats = RedecryptUtdsStats {
        selected: 10,
        attempted: 8,
        decrypted: 3,
        still_pending: 7,
        timed_out: false,
    };
    let stub = Arc::new(StubLifecycle::redecrypt_failing(RedecryptOutcome::Ok(
        stats,
    )));
    let app = lifecycle_app(store, stub.clone());

    let (status, resp) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{id}/utds/redecrypt"),
        None,
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["data"]["selected"], 10);
    assert_eq!(resp["data"]["attempted"], 8);
    assert_eq!(resp["data"]["decrypted"], 3);
    assert_eq!(resp["data"]["still_pending"], 7);
    assert_eq!(resp["data"]["timed_out"], false);
    assert_eq!(stub.redecrypt_calls(), vec![id]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn redecrypt_utds_error_maps_to_status() {
    let store = store().await;
    let id = Uuid::new_v4();

    let cases = [
        (
            RedecryptOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            RedecryptOutcome::Conflict("not active".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            RedecryptOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = lifecycle_app(
            store.clone(),
            Arc::new(StubLifecycle::redecrypt_failing(outcome)),
        );
        let (status, err) = request(
            &app,
            "POST",
            &format!("/v1/accounts/{id}/utds/redecrypt"),
            None,
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

// ---- Interactive SAS verification (M7a PR6) ----

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_start_succeeds_and_returns_flow_id() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-abc"));
    let app = verify_app(store, verify.clone());

    let account_id = Uuid::new_v4();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify"),
        Some(json!({ "device_id": "TRUSTEDDEV" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["flow_id"], "$flow-abc");
    // The handler forwarded the id + device straight to the port.
    assert_eq!(
        verify.calls(),
        vec![VerifyCall::Start {
            account_id,
            user_id: None,
            device_id: Some("TRUSTEDDEV".to_owned()),
        }]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_start_rejects_ambiguous_target_before_service() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-unused"));
    let app = verify_app(store, verify.clone());

    let account_id = Uuid::new_v4();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify"),
        Some(json!({ "user_id": "@peer:localhost", "device_id": "TRUSTEDDEV" })),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("exactly one verification target"));
    assert!(verify.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_start_rejects_missing_target_before_service() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-unused"));
    let app = verify_app(store, verify.clone());

    let account_id = Uuid::new_v4();
    let (status, body) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify"),
        Some(json!({})),
        Some(&bearer()),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"]["message"]
        .as_str()
        .unwrap()
        .contains("neither a device_id nor a user_id"));
    assert!(verify.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_get_returns_flow_state_dto() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-xyz"));
    let app = verify_app(store, verify.clone());
    let account_id = Uuid::new_v4();

    let (status, body) = get(&app, &format!("/v1/accounts/{account_id}/verify/$flow-xyz")).await;

    assert_eq!(status, StatusCode::OK);
    let flow = &body["data"];
    assert_eq!(flow["flow_id"], "$flow-xyz");
    assert_eq!(flow["device_id"], "TRUSTEDDEV");
    assert_eq!(flow["stage"], "keys_exchanged");
    assert_eq!(flow["emoji"][0]["symbol"], "🐶");
    assert_eq!(flow["emoji"][0]["description"], "Dog");
    assert_eq!(flow["decimals"][0], 1234);
    assert_eq!(flow["decimals"][2], 9012);
    assert!(flow["cancel_reason"].is_null());
    assert_eq!(flow["needs_accept"], false);

    assert_eq!(
        verify.calls(),
        vec![VerifyCall::Get {
            account_id,
            flow_id: "$flow-xyz".to_owned(),
        }]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_list_returns_flows() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-1"));
    let app = verify_app(store, verify.clone());
    let account_id = Uuid::new_v4();

    let (status, body) = get(&app, &format!("/v1/accounts/{account_id}/verify")).await;

    assert_eq!(status, StatusCode::OK);
    let flows = body["data"].as_array().expect("data array");
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0]["flow_id"], "$flow-1");
    assert_eq!(verify.calls(), vec![VerifyCall::List { account_id }]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_accept_confirm_and_cancel_return_204_and_route() {
    let store = store().await;
    let verify = Arc::new(StubVerification::ok("$flow-2"));
    let app = verify_app(store, verify.clone());
    let account_id = Uuid::new_v4();

    let (status, _) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify/$flow-2/accept"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify/$flow-2/confirm"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _) = request(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/verify/$flow-2/cancel"),
        None,
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    assert_eq!(
        verify.calls(),
        vec![
            VerifyCall::Accept {
                account_id,
                flow_id: "$flow-2".to_owned(),
            },
            VerifyCall::Confirm {
                account_id,
                flow_id: "$flow-2".to_owned(),
            },
            VerifyCall::Cancel {
                account_id,
                flow_id: "$flow-2".to_owned(),
            },
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verify_error_maps_to_status() {
    let store = store().await;
    let account_id = Uuid::new_v4();
    let body = json!({ "device_id": "D" });

    let cases = [
        (
            VerifyOutcome::NotFound("nope".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            VerifyOutcome::NotActive("logged out".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            VerifyOutcome::Conflict("wrong stage".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            VerifyOutcome::BadRequest("unknown device".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            VerifyOutcome::Upstream("hs down".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            VerifyOutcome::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = verify_app(store.clone(), Arc::new(StubVerification::failing(outcome)));
        let (status, err) = request(
            &app,
            "POST",
            &format!("/v1/accounts/{account_id}/verify"),
            Some(body.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

// ---- Per-event verification bundle (M7c) ----

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verification_bundle_returns_snapshot_and_current() {
    let store = store().await;
    let app = trust_app(store, Arc::new(StubTrust::ok()));
    let account_id = Uuid::new_v4();

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/$evt:localhost/verification"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$evt:localhost");
    assert_eq!(body["data"]["sender"], "@bob:localhost");
    // The at-decrypt snapshot half.
    assert_eq!(body["data"]["snapshot"]["sender_trust"], "verified");
    assert_eq!(body["data"]["snapshot"]["device_id"], "BOBDEVICE");
    // Megolm session provenance rides the snapshot half.
    assert_eq!(body["data"]["snapshot"]["session_id"], "session-1");
    assert_eq!(body["data"]["snapshot"]["forwarded"], false);
    // The live-evidence half — separate from the snapshot.
    assert_eq!(body["data"]["current"]["device_cross_signed"], true);
    assert_eq!(body["data"]["current"]["identity_verified"], true);
    assert_eq!(body["data"]["current"]["verification_violation"], false);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn verification_bundle_error_maps_to_status() {
    let store = store().await;
    let account_id = Uuid::new_v4();

    let cases = [
        (
            (|| axon_api::TrustError::NotFound("no event".into())) as fn() -> axon_api::TrustError,
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            || axon_api::TrustError::NotActive("logged out".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            || axon_api::TrustError::Upstream("hs down".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            || axon_api::TrustError::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (make_err, want_status, want_code) in cases {
        let app = trust_app(store.clone(), Arc::new(StubTrust::failing(make_err)));
        let (status, err) = get(
            &app,
            &format!("/v1/accounts/{account_id}/events/$evt:localhost/verification"),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

// ---- Device-list / discovery (M16, ADR 0060) ----

#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_devices_defaults_to_own_user() {
    let store = store().await;
    let app = devices_app(store, Arc::new(StubDeviceList::ok()));
    let account_id = Uuid::new_v4();

    let (status, body) = get(&app, &format!("/v1/accounts/{account_id}/devices")).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["user_id"], "@alice:localhost");
    let devices = body["data"]["devices"].as_array().expect("devices array");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["device_id"], "ALICEDEVICE");
    assert_eq!(devices[0]["display_name"], "Alice's Phone");
    assert_eq!(devices[0]["is_verified"], false);
    assert_eq!(devices[0]["is_cross_signed_by_owner"], false);
    assert_eq!(devices[0]["local_trust_state"], "unset");
    assert_eq!(devices[0]["algorithms"][0], "m.megolm.v1.aes-sha2");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_devices_with_explicit_user_id() {
    let store = store().await;
    let stub = Arc::new(StubDeviceList::ok());
    let app = devices_app(store, stub.clone());
    let account_id = Uuid::new_v4();

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/devices?user_id=@bob:localhost"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    // The stub always returns its canned list regardless of the requested
    // user; what this test asserts is that the query param actually reached
    // the port.
    assert_eq!(stub.calls(), vec![Some("@bob:localhost".to_owned())]);
    assert!(body["data"]["devices"].as_array().is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_devices_empty_is_200_not_404() {
    let store = store().await;
    let stub = Arc::new(StubDeviceList::empty("@nobody:localhost"));
    let app = devices_app(store, stub);
    let account_id = Uuid::new_v4();

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/devices?user_id=@nobody:localhost"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["devices"].as_array().unwrap().len(), 0);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_devices_error_maps_to_status() {
    let store = store().await;
    let account_id = Uuid::new_v4();

    let cases = [
        (
            (|| axon_api::DeviceListError::NotFound("no account".into()))
                as fn() -> axon_api::DeviceListError,
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            || axon_api::DeviceListError::NotActive("logged out".into()),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            || axon_api::DeviceListError::BadRequest("bad user id".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            || axon_api::DeviceListError::Upstream("hs down".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            || axon_api::DeviceListError::Internal,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
        ),
    ];

    for (make_err, want_status, want_code) in cases {
        let app = devices_app(store.clone(), Arc::new(StubDeviceList::failing(make_err)));
        let (status, err) = get(&app, &format!("/v1/accounts/{account_id}/devices")).await;
        assert_eq!(status, want_status);
        assert_eq!(err["error"]["code"], want_code);
    }
}

/// M8b: the relation-aggregation read endpoints resolve over relations that land
/// far outside the default timeline window, and the timeline read serves the
/// collapsed/edited view. Exercises reactions (tally, dedup, `me`, redaction),
/// the collapsed timeline (edited body in place, no stray edit rows), the edits
/// trail, replies, and threads + a thread-scoped paginated timeline.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn aggregation_api_end_to_end() {
    let store = store().await;
    let pool = store.pool().clone();
    let me_user = format!("@agg-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&me_user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!agg-{}:localhost", Uuid::new_v4());

    // The base message at ts=1000; every relation below lands *far later* (ts 2k–9k)
    // so a naive client window over the newest page would miss them.
    let msg = insert_message(&store, account_id, &room_id, 1_000, "hello").await;

    // --- Reactions: 👍 from alice (twice → dedup) + from me; ❤️ from bob; a 👎
    // from carol that gets redacted (drops from the tally, leaving the rest). ---
    let react = |sender: &'static str, ts: i64, target: String, key: &'static str| {
        let store = store.clone();
        let room_id = room_id.clone();
        async move {
            insert_relation(
                &store,
                account_id,
                &room_id,
                sender,
                ts,
                "m.reaction",
                json!({}),
                json!({ "rel_type": "m.annotation", "event_id": target, "key": key }),
            )
            .await
        }
    };
    react("@alice:localhost", 9_000, msg.clone(), "👍").await;
    react("@alice:localhost", 9_001, msg.clone(), "👍").await; // duplicate (sender,key)
    let my_thumb = insert_relation(
        &store,
        account_id,
        &room_id,
        &me_user,
        9_002,
        "m.reaction",
        json!({}),
        json!({ "rel_type": "m.annotation", "event_id": msg.clone(), "key": "👍" }),
    )
    .await;
    react("@bob:localhost", 9_003, msg.clone(), "❤️").await;
    let downvote = react("@carol:localhost", 9_004, msg.clone(), "👎").await;
    insert_redaction(&store, account_id, &room_id, 9_005, &downvote).await;

    let app = read_app(store.clone());

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{msg}/reactions"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let tally = &body["data"];
    assert_eq!(tally["👍"]["count"], 2, "alice + me, the dup counts once");
    assert_eq!(tally["👍"]["me"], true);
    let senders = tally["👍"]["senders"].as_array().expect("senders");
    assert!(senders.iter().any(|s| s == "@alice:localhost"));
    assert!(senders.iter().any(|s| s == me_user.as_str()));
    assert_eq!(tally["❤️"]["count"], 1);
    assert_eq!(tally["❤️"]["me"], false);
    assert!(tally.get("👎").is_none(), "redacted reaction drops out");
    // my_event_ids carries the account user's own reaction event(s) for the key —
    // the ids a client redacts to unreact — and is empty for keys we didn't send.
    let mine = tally["👍"]["my_event_ids"]
        .as_array()
        .expect("my_event_ids");
    assert_eq!(mine.len(), 1, "only my own 👍 reaction event");
    assert_eq!(mine[0], my_thumb.as_str());
    assert_eq!(
        tally["❤️"]["my_event_ids"],
        json!([]),
        "no own reaction event for a key we didn't send"
    );

    // An event with no reactions → empty object, not a 404.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/$nobody:localhost/reactions"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({}));

    // --- Edits: two valid edits by the original sender (latest wins) + one from a
    // non-sender (ignored by the collapse, but present in the forensic trail). ---
    let edit = |sender: &'static str, ts: i64, new_body: &'static str| {
        let store = store.clone();
        let room_id = room_id.clone();
        let target = msg.clone();
        async move {
            insert_relation(
                &store,
                account_id,
                &room_id,
                sender,
                ts,
                "m.room.message",
                json!({
                    "msgtype": "m.text",
                    "body": format!("* {new_body}"),
                    "m.new_content": { "msgtype": "m.text", "body": new_body },
                }),
                json!({ "rel_type": "m.replace", "event_id": target }),
            )
            .await
        }
    };
    edit("@alice:localhost", 2_000, "hello (v2)").await;
    edit("@alice:localhost", 3_000, "hello (v3)").await; // latest valid edit
    edit("@mallory:localhost", 4_000, "PWNED").await; // non-sender → not honored

    // Timeline serves the collapsed/edited view: msg's body is the latest edit,
    // `edited`/`edit_count` are set, and no standalone m.replace rows appear.
    let (status, page) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events = page["data"]["events"].as_array().expect("events");
    let m = events
        .iter()
        .find(|e| e["event_id"] == msg.as_str())
        .expect("base message present in timeline");
    assert_eq!(m["body"], "hello (v3)", "non-sender edit must not win");
    assert_eq!(m["edited"], true);
    assert_eq!(m["edit_count"], 2, "two valid edits; mallory's is excluded");
    assert!(
        events
            .iter()
            .all(|e| e["relates_to"]["rel_type"] != "m.replace"),
        "standalone edit rows must be collapsed out of the timeline"
    );

    // The forensic edits trail is unfiltered (includes the non-sender edit), oldest
    // first.
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{msg}/edits"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let edits = body["data"].as_array().expect("edits");
    assert_eq!(edits.len(), 3, "two valid + one non-sender, all preserved");
    assert_eq!(edits[0]["body"], "* hello (v2)", "oldest first");

    // --- Replies: a plain reply (no rel_type) is found via nested m.in_reply_to;
    // thread members (below) must not bleed into it. ---
    let reply = insert_relation(
        &store,
        account_id,
        &room_id,
        "@bob:localhost",
        5_000,
        "m.room.message",
        json!({ "msgtype": "m.text", "body": "a reply" }),
        json!({ "m.in_reply_to": { "event_id": msg.clone() } }),
    )
    .await;
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{msg}/replies"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let replies = body["data"].as_array().expect("replies");
    assert_eq!(replies.len(), 1, "only the plain reply, not thread members");
    assert_eq!(replies[0]["event_id"], reply.as_str());
    assert_eq!(replies[0]["body"], "a reply");

    // --- Threads: two thread replies rooted at msg → one thread, reply_count 2,
    // latest is the newest; the thread timeline pages reverse-chronologically. ---
    let thread = |ts: i64, body: &'static str| {
        let store = store.clone();
        let room_id = room_id.clone();
        let root = msg.clone();
        async move {
            insert_relation(
                &store,
                account_id,
                &room_id,
                "@bob:localhost",
                ts,
                "m.room.message",
                json!({ "msgtype": "m.text", "body": body }),
                json!({
                    "rel_type": "m.thread",
                    "event_id": root,
                    "m.in_reply_to": { "event_id": root, "is_falling_back": true },
                }),
            )
            .await
        }
    };
    let t1 = thread(6_000, "thread 1").await;
    let t2 = thread(6_001, "thread 2").await;

    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/threads"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let threads = body["data"].as_array().expect("threads");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["root_event_id"], msg.as_str());
    assert_eq!(threads[0]["reply_count"], 2);
    assert_eq!(threads[0]["latest_reply_event_id"], t2.as_str());
    assert_eq!(threads[0]["latest_reply_ts"], 6_001);

    // Thread-scoped timeline, paginated: page 1 (limit 1) → [t2] + cursor;
    // page 2 → [t1]; only thread members appear, newest first.
    let base = format!("/v1/accounts/{account_id}/rooms/{room_id}/threads/{msg}/timeline");
    let (status, page1) = get(&app, &format!("{base}?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let evs = page1["data"]["events"].as_array().expect("events");
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["event_id"], t2.as_str());
    let cursor = page1["data"]["next_cursor"].as_str().expect("next_cursor");

    let (status, page2) = get(&app, &format!("{base}?limit=1&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    let evs2 = page2["data"]["events"].as_array().expect("events");
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0]["event_id"], t1.as_str());

    // An unknown thread root → an empty page, not a 404.
    let (status, empty) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/threads/$nope:localhost/timeline"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["data"]["events"].as_array().expect("events").len(), 0);

    // A malformed cursor on the thread timeline is a 400, like the room timeline.
    let (status, err) = get(&app, &format!("{base}?cursor=not-a-cursor")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// Regression for the unreact round-trip after relation aggregation (Adam's M8b
/// review, finding 1): the collapsed timeline strips raw `m.reaction` rows, so a
/// client can no longer recover its own reaction event ids by scanning events. It
/// must instead read them from the aggregated tally's `my_event_ids`. This walks
/// react → reload the timeline → withdraw (redact the id from `my_event_ids`) →
/// reload again and confirm the reaction is gone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn unreact_uses_aggregated_reaction_ids_from_timeline() {
    let store = store().await;
    let pool = store.pool().clone();
    let me_user = format!("@unreact-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&me_user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!unreact-{}:localhost", Uuid::new_v4());

    let msg = insert_message(&store, account_id, &room_id, 1_000, "hello").await;
    // I react with 👍; the raw reaction lands far later than the message.
    let my_reaction = insert_relation(
        &store,
        account_id,
        &room_id,
        &me_user,
        9_000,
        "m.reaction",
        json!({}),
        json!({ "rel_type": "m.annotation", "event_id": msg.clone(), "key": "👍" }),
    )
    .await;

    let app = read_app(store.clone());
    let timeline = format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline");

    // Reload the timeline: the raw reaction row is gone, but the aggregated tally
    // on the message carries my_event_ids — the id a client redacts to unreact.
    let (status, page) = get(&app, &timeline).await;
    assert_eq!(status, StatusCode::OK);
    let events = page["data"]["events"].as_array().expect("events");
    assert!(
        !events.iter().any(|e| e["event_id"] == my_reaction.as_str()),
        "raw m.reaction must not appear in the collapsed timeline"
    );
    let m = events
        .iter()
        .find(|e| e["event_id"] == msg.as_str())
        .expect("base message present");
    assert_eq!(m["reactions"]["👍"]["count"], 1);
    assert_eq!(m["reactions"]["👍"]["me"], true);
    let mine = m["reactions"]["👍"]["my_event_ids"]
        .as_array()
        .expect("my_event_ids");
    assert_eq!(mine, &[json!(my_reaction)], "the id to redact to unreact");

    // Withdraw: redact exactly the id the client read from my_event_ids.
    insert_redaction(&store, account_id, &room_id, 9_001, &my_reaction).await;

    // Reload again: the reaction is gone from the message's tally entirely.
    let (status, page) = get(&app, &timeline).await;
    assert_eq!(status, StatusCode::OK);
    let m = page["data"]["events"]
        .as_array()
        .expect("events")
        .iter()
        .find(|e| e["event_id"] == msg.as_str())
        .expect("base message present")
        .clone();
    assert!(
        m["reactions"].is_null() || m["reactions"].get("👍").is_none(),
        "withdrawn reaction drops from the tally"
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// M12 device-state (`/v1/devices/{device_id}/state/{namespace}`): PUT
/// merge-upserts and GET returns the cross-device LWW-merged view; `null`
/// tombstones a key; parameter errors are readable 400s/404s.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn device_state_put_get_merge_and_tombstone() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@devstate-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let app = read_app(store.clone());
    let device_a = Uuid::new_v4();
    let device_b = Uuid::new_v4();
    let uri = |device: Uuid| format!("/v1/devices/{device}/state/drafts?account_id={account_id}");

    // A namespace never written reads as an empty map, not a 404.
    let (status, body) = get(&app, &uri(device_a)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["namespace"], "drafts");
    assert_eq!(body["data"]["entries"], json!({}));

    // Device A writes two room drafts in one merge-upsert.
    let (status, body) = request(
        &app,
        "PUT",
        &uri(device_a),
        Some(json!({ "entries": {
            "!one:localhost": { "text": "draft one" },
            "!two:localhost": { "text": "draft two" },
        }})),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["updated_at"].is_string());

    // Device B overwrites one key later; the merged GET shows B's value winning
    // and A's untouched key surviving (merge, not replace).
    let (status, _) = request(
        &app,
        "PUT",
        &uri(device_b),
        Some(json!({ "entries": { "!one:localhost": { "text": "B wins" } } })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = get(&app, &uri(device_a)).await;
    assert_eq!(status, StatusCode::OK);
    let entries = &body["data"]["entries"];
    assert_eq!(entries["!one:localhost"]["value"]["text"], "B wins");
    assert_eq!(entries["!one:localhost"]["device_id"], device_b.to_string());
    assert_eq!(entries["!two:localhost"]["value"]["text"], "draft two");
    assert_eq!(entries["!two:localhost"]["device_id"], device_a.to_string());

    // A null entry tombstones the key: gone from the merged view even though
    // device A's older row still exists underneath.
    let (status, _) = request(
        &app,
        "PUT",
        &uri(device_b),
        Some(json!({ "entries": { "!two:localhost": null } })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = get(&app, &uri(device_a)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["entries"].get("!two:localhost").is_none());

    // Parameter errors: missing account_id → 400; unknown account → 404;
    // malformed device UUID → 400; empty entries → 400; no token → 401.
    let (status, body) = get(&app, &format!("/v1/devices/{device_a}/state/drafts")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");

    let unknown = Uuid::new_v4();
    let (status, body) = get(
        &app,
        &format!("/v1/devices/{device_a}/state/drafts?account_id={unknown}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    let (status, _) = get(
        &app,
        &format!("/v1/devices/not-a-uuid/state/drafts?account_id={account_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = request(
        &app,
        "PUT",
        &uri(device_a),
        Some(json!({ "entries": {} })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");

    let (status, _) = request(&app, "GET", &uri(device_a), None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// ADR 0131: every GET carries a cursor; passing it back as `since` returns
/// only the keys written since, with a deleted key as `null`; a malformed
/// cursor is a 400 and one from the future is answered in full.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn device_state_since_cursor_returns_a_delta() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@devstate-since-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let app = read_app(store.clone());
    let device = Uuid::new_v4();
    let base = format!("/v1/devices/{device}/state/read_markers?account_id={account_id}");

    // Two markers written long before any overlap reaches.
    for key in ["!kept:localhost", "!cleared:localhost"] {
        sqlx_core::query::query(
            "INSERT INTO device_state (account_id, device_id, namespace, key, value, updated_at) \
             VALUES ($1, $2, 'read_markers', $3, '{\"event_id\": \"$old\"}', now() - interval '2 hours')",
        )
        .bind(account_id)
        .bind(device)
        .bind(key)
        .execute(&pool)
        .await
        .expect("backdated marker");
    }

    let (status, body) = get(&app, &base).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["full"], true);
    assert_eq!(body["data"]["entries"].as_object().unwrap().len(), 2);
    let cursor = body["data"]["cursor"].as_str().expect("cursor").to_owned();

    let (status, _) = request(
        &app,
        "PUT",
        &base,
        Some(json!({ "entries": {
            "!new:localhost": { "event_id": "$new" },
            "!cleared:localhost": null,
        }})),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = get(&app, &format!("{base}&since={cursor}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["full"], false);
    let entries = body["data"]["entries"].as_object().expect("entries");
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort();
    assert_eq!(keys, ["!cleared:localhost", "!new:localhost"]);
    assert_eq!(entries["!cleared:localhost"]["value"], Value::Null);
    assert_eq!(entries["!new:localhost"]["value"]["event_id"], "$new");
    let next = body["data"]["cursor"].as_str().expect("next cursor");
    assert!(
        next.parse::<i64>().unwrap() >= cursor.parse::<i64>().unwrap(),
        "the cursor never moves backwards"
    );

    for bad in ["nope", "-1", "1.5", "", "00123", "%2B123", "0123"] {
        let (status, body) = get(&app, &format!("{base}&since={bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "since={bad:?}");
        assert_eq!(body["error"]["code"], "bad_request");
    }

    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp_micros();
    let (status, body) = get(&app, &format!("{base}&since={future}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["full"], true, "a future cursor reads in full");
    let entries = body["data"]["entries"].as_object().expect("entries");
    let mut keys: Vec<&String> = entries.keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["!kept:localhost", "!new:localhost"],
        "no tombstones in full"
    );

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// M12 device-state write caps (ADR 0048): values are opaque, so the handler
/// bounds size, not shape — oversized values/keys/namespaces and over-long
/// entry lists are readable 400s, and boundary-sized writes still land.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn device_state_put_rejects_oversized_writes() {
    let store = store().await;
    let pool = store.pool().clone();
    let account_id = store
        .upsert_account(
            &format!("@devstate-caps-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let app = read_app(store.clone());
    let device_id = Uuid::new_v4();
    let uri = format!("/v1/devices/{device_id}/state/drafts?account_id={account_id}");
    let auth = bearer();
    let put = |body: Value| request(&app, "PUT", &uri, Some(body), Some(auth.as_str()));

    // A value over 64 KiB serialized is refused…
    let big = "x".repeat(64 * 1024 + 1);
    let (status, body) = put(json!({ "entries": { "!r:hs": { "text": big } } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");

    // …while a comfortably large draft still lands.
    let fits = "x".repeat(32 * 1024);
    let (status, _) = put(json!({ "entries": { "!r:hs": { "text": fits } } })).await;
    assert_eq!(status, StatusCode::OK);

    // More than 64 entries in one merge-upsert is refused; 64 is accepted.
    let too_many: serde_json::Map<String, Value> = (0..65)
        .map(|i| (format!("!room-{i}:hs"), json!({ "text": "x" })))
        .collect();
    let (status, _) = put(json!({ "entries": too_many })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let at_cap: serde_json::Map<String, Value> = (0..64)
        .map(|i| (format!("!room-{i}:hs"), json!({ "text": "x" })))
        .collect();
    let (status, _) = put(json!({ "entries": at_cap })).await;
    assert_eq!(status, StatusCode::OK);

    // A key over 512 bytes is refused.
    let long_key = format!("!{}:hs", "k".repeat(513));
    let (status, _) = put(json!({ "entries": { long_key: { "text": "x" } } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A namespace over 64 bytes is refused on write (reads stay unrestricted —
    // an unknown namespace is just an empty map).
    let long_ns = "n".repeat(65);
    let ns_uri = format!("/v1/devices/{device_id}/state/{long_ns}?account_id={account_id}");
    let (status, _) = request(
        &app,
        "PUT",
        &ns_uri,
        Some(json!({ "entries": { "!r:hs": { "text": "x" } } })),
        Some(&bearer()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = get(&app, &ns_uri).await;
    assert_eq!(status, StatusCode::OK);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// `GET /v1/invites` returns persisted pending invites (ADR 0091) and an
/// empty list when there are none.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_invites_returns_persisted_rows() {
    let store = store().await;
    let pool = store.pool().clone();

    let account_id = store
        .upsert_account(
            &format!("@invite-http-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!inv-{}:localhost", Uuid::new_v4());
    store
        .upsert_room_invite(
            account_id,
            &room_id,
            &RoomInviteSnapshot {
                name: Some("Invited Room".to_owned()),
                avatar_url: None,
                topic: None,
                canonical_alias: None,
                room_type: None,
                inviter_user_id: "@alice:localhost".to_owned(),
                inviter_display_name: Some("Alice".to_owned()),
                is_direct: true,
                encrypted: false,
            },
        )
        .await
        .expect("seed invite");

    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let app = axon_api::router(AppState::new(
        store.clone(),
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(Uuid::nil())),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok()),
        Arc::new(StubMediaProxy),
        None,
    ));

    let (status, body) = get(&app, &format!("/v1/invites?account_id={account_id}")).await;
    assert_eq!(status, StatusCode::OK);
    let invites = body["data"].as_array().expect("data array");
    let invite = invites
        .iter()
        .find(|row| row["room_id"] == room_id.as_str())
        .expect("seeded invite");
    assert_eq!(invite["name"], "Invited Room");
    assert_eq!(invite["inviter_user_id"], "@alice:localhost");
    assert_eq!(invite["inviter_display_name"], "Alice");
    assert_eq!(invite["is_direct"], true);
    assert_eq!(invite["encrypted"], false);

    let (status, empty) = get(&app, &format!("/v1/invites?account_id={}", Uuid::new_v4())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["data"].as_array().expect("data").len(), 0);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
        .bind(account_id)
        .execute(&pool)
        .await
        .expect("cleanup");
}

/// Instance preferences (ADR 0103): GET 404 when unset, PUT last-write-wins,
/// unknown keys and invalid `space_order` values are 400, oversized values
/// are 400.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn preferences_put_get_allowlist_and_validation() {
    let store = store().await;
    with_isolated_preference(&store, "space_order", || async {
        let app = read_app(store.clone());
        let device_id = Uuid::new_v4();
        let account = Uuid::new_v4();
        let uri = "/v1/preferences/space_order";
        let space = format!("{account}/!space:localhost");

        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "not_found");

        let (status, body) = get(&app, "/v1/preferences/not_a_real_key").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let (status, body) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": { "spaces": [space] } })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["data"]["updated_at"].is_string());

        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["key"], "space_order");
        assert_eq!(body["data"]["value"]["spaces"][0], space);

        let (status, _) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": { "spaces": [] } })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["value"]["spaces"], json!([]));

        let (status, body) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": { "spaces": ["not-a-key"] } })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let (status, body) = request(
            &app,
            "PUT",
            "/v1/preferences/nope",
            Some(json!({ "device_id": device_id, "value": { "spaces": [] } })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let big = "x".repeat(64 * 1024 + 1);
        let (status, body) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": { "spaces": [big] } })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");
    })
    .await;
}

/// The message-gesture key accepts the complete v1 document and rejects a
/// duplicate action through the real authenticated route.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn message_gesture_preferences_put_get_and_validate() {
    let store = store().await;
    with_isolated_preference(&store, "message_gestures", || async {
        let app = read_app(store.clone());
        let device_id = Uuid::new_v4();
        let uri = "/v1/preferences/message_gestures";
        let default_value = json!({
            "schema_version": 1,
            "bindings": {
                "double_tap": "react",
                "touch_and_hold": "thread",
                "swipe_left": "reply",
            },
            "reaction_emoji": "👍",
        });

        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "not_found");

        let (status, body) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": default_value })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["data"]["updated_at"].is_string());

        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["key"], "message_gestures");
        assert_eq!(body["data"]["value"], default_value);

        let duplicate = json!({
            "schema_version": 1,
            "bindings": {
                "double_tap": "reply",
                "touch_and_hold": null,
                "swipe_left": "reply",
            },
            "reaction_emoji": "👍",
        });
        let (status, body) = request(
            &app,
            "PUT",
            uri,
            Some(json!({ "device_id": device_id, "value": duplicate })),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "bad_request");

        let (status, body) = get(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["value"], default_value,
            "a rejected write must not replace the valid preference"
        );
    })
    .await;
}

/// A panic inside the wrapped body must still unlock the advisory lock, or
/// the next caller hangs until the connection is closed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn space_order_lock_releases_on_panic() {
    use futures_util::future::FutureExt;
    use std::time::Duration;

    let store = store().await;
    let panicked = std::panic::AssertUnwindSafe(async {
        with_isolated_preference(&store, "space_order", || async {
            panic!("boom");
        })
        .await;
    })
    .catch_unwind()
    .await;
    assert!(panicked.is_err(), "inner panic must propagate");

    let second = tokio::time::timeout(
        Duration::from_secs(5),
        with_isolated_preference(&store, "space_order", || async {}),
    )
    .await;
    assert!(
        second.is_ok(),
        "a later with_isolated_preference must not hang on a leaked lock"
    );
}

/// Drive the typed detail read with real PostgreSQL state. No upstream port
/// is installed, so this also proves that the metadata read stays local.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_typed_snapshots() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@metadata-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!metadata-{}:localhost", Uuid::new_v4());
    let alias_content = json!({
        "alias": "#main:localhost", "alt_aliases": ["#other:remote.example"],
        "org.example.unexposed": "not returned"
    });
    for (event_type, content) in [
        ("m.room.canonical_alias", alias_content),
        (
            "m.room.create",
            json!({
                "room_version": "12", "m.federate": false, "type": "m.space",
                "additional_creators": ["@bob:localhost"],
                "predecessor": {"room_id": "!old:localhost", "event_id": "$old:localhost"}
            }),
        ),
        (
            "m.room.join_rules",
            json!({
                "join_rule": "restricted", "allow": [
                    {"type": "m.room_membership", "room_id": "!parent:localhost"},
                    {"type": "org.example.condition"}
                ]
            }),
        ),
        (
            "m.room.encryption",
            json!({
                "algorithm": "m.megolm.v1.aes-sha2",
                "rotation_period_ms": 86400000, "rotation_period_msgs": 20
            }),
        ),
        (
            "m.room.power_levels",
            json!({
                "users": {"@bob:localhost": "  +60 "},
                "events": {"m.room.name": "70"}, "notifications": {"room": "80"},
                "state_default": 90
            }),
        ),
        (
            "m.room.server_acl",
            json!({
                "allow_ip_literals": false, "allow": ["*"], "deny": ["bad.example"]
            }),
        ),
        (
            "m.room.history_visibility",
            json!({"history_visibility": "shared"}),
        ),
        ("m.room.guest_access", json!({"guest_access": "forbidden"})),
    ] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type,
                state_key: "",
                event_id: &format!("${event_type}:localhost"),
                sender: "@alice:localhost",
                origin_ts: 1234,
                content: Some(content),
            })
            .await
            .unwrap();
    }
    // A non-singleton tuple must not be treated as the singleton value.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.canonical_alias",
            state_key: "malformed",
            event_id: "$non-singleton:localhost",
            sender: "@alice:localhost",
            origin_ts: 2000,
            content: Some(json!({"alias": "#wrong:localhost"})),
        })
        .await
        .unwrap();
    let app = read_app(store.clone());
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/metadata"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = &body["data"];
    for key in [
        "aliases",
        "creation",
        "join_rules",
        "encryption",
        "power_levels",
        "server_acl",
        "history_visibility",
        "guest_access",
    ] {
        assert_eq!(data[key]["status"], "available");
        assert_eq!(data[key]["sender"], "@alice:localhost");
        assert_eq!(data[key]["origin_ts"], 1234);
        assert!(data[key]["event_id"].as_str().unwrap().starts_with('$'));
    }
    assert_eq!(data["aliases"]["content"]["alias"], "#main:localhost");
    assert_eq!(
        data["aliases"]["content"]["alt_aliases"],
        json!(["#other:remote.example"])
    );
    assert!(data["aliases"]["content"]
        .get("org.example.unexposed")
        .is_none());
    assert_eq!(data["creation"]["content"]["room_version"], "12");
    assert_eq!(data["creation"]["content"]["creator"], Value::Null);
    assert_eq!(
        data["creation"]["content"]["additional_creators"],
        json!(["@bob:localhost"])
    );
    assert_eq!(data["creation"]["content"]["federate"], false);
    assert_eq!(data["creation"]["content"]["room_type"], "m.space");
    assert_eq!(
        data["creation"]["content"]["predecessor"]["event_id"],
        "$old:localhost"
    );
    assert_eq!(
        data["join_rules"]["content"]["allow"][0]["room_id"],
        "!parent:localhost"
    );
    assert_eq!(
        data["join_rules"]["content"]["allow"][1]["type"],
        "org.example.condition"
    );
    assert_eq!(
        data["encryption"]["content"]["rotation_period_ms"],
        86400000
    );
    assert_eq!(data["encryption"]["content"]["rotation_period_msgs"], 20);
    assert_eq!(data["power_levels"]["content"]["events"]["m.room.name"], 70);
    assert_eq!(data["power_levels"]["content"]["notifications"]["room"], 80);
    assert_eq!(data["power_levels"]["content"]["invite"], Value::Null);
    assert_eq!(
        data["server_acl"]["content"]["deny"],
        json!(["bad.example"])
    );
    assert_eq!(
        data["history_visibility"]["content"]["history_visibility"],
        "shared"
    );
    assert_eq!(data["guest_access"]["content"]["guest_access"], "forbidden");
    store.delete_account_row(account_id).await.unwrap();
}

/// Replacements, explicit removals, withheld/redacted content, account
/// boundaries, and unknown rooms must not reuse or invent metadata values.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_replacement_and_unknown_state() {
    let store = store().await;
    let mut accounts = Vec::new();
    for _ in 0..2 {
        accounts.push(
            store
                .upsert_account(
                    &format!("@metadata-{}:localhost", Uuid::new_v4()),
                    "https://hs.example.org",
                )
                .await
                .unwrap()
                .account_id,
        );
    }
    let room_id = format!("!metadata-{}:localhost", Uuid::new_v4());
    let app = read_app(store.clone());
    for (origin_ts, content, expected_aliases, expected_status) in [
        (
            1,
            Some(json!({"alias": "#main:localhost", "alt_aliases": ["#old:localhost"]})),
            json!(["#old:localhost"]),
            "available",
        ),
        (2, Some(json!({"alt_aliases": []})), json!([]), "available"),
        (3, None, Value::Null, "unavailable"),
        (4, Some(Value::Null), Value::Null, "unavailable"),
    ] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id: accounts[0],
                room_id: &room_id,
                event_type: "m.room.canonical_alias",
                state_key: "",
                event_id: &format!("$aliases-{origin_ts}:localhost"),
                sender: "@alice:localhost",
                origin_ts,
                content,
            })
            .await
            .unwrap();
        let (_, body) = get(
            &app,
            &format!("/v1/accounts/{}/rooms/{room_id}/metadata", accounts[0]),
        )
        .await;
        let aliases = &body["data"]["aliases"];
        assert_eq!(aliases["status"], expected_status);
        assert_eq!(aliases["content"]["alt_aliases"], expected_aliases);
        assert_eq!(
            aliases["event_id"],
            format!("$aliases-{origin_ts}:localhost")
        );
        if origin_ts == 2 {
            assert_eq!(aliases["content"]["alias"], Value::Null);
        }
        if origin_ts >= 3 {
            assert_eq!(aliases["content"], Value::Null);
        }
    }
    // Existing storage contract rejects an older replay; metadata follows it.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id: accounts[0],
            room_id: &room_id,
            event_type: "m.room.canonical_alias",
            state_key: "",
            event_id: "$stale:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({"alias": "#old:localhost"})),
        })
        .await
        .unwrap();
    let (_, body) = get(
        &app,
        &format!("/v1/accounts/{}/rooms/{room_id}/metadata", accounts[0]),
    )
    .await;
    assert_eq!(body["data"]["aliases"]["status"], "unavailable");
    for (account_id, target) in [
        (accounts[1], room_id.as_str()),
        (accounts[0], "!unknown:localhost"),
        (Uuid::new_v4(), room_id.as_str()),
    ] {
        let (status, body) = get(
            &app,
            &format!("/v1/accounts/{account_id}/rooms/{target}/metadata"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for snapshot in body["data"].as_object().unwrap().values() {
            assert_eq!(snapshot["status"], "unknown");
            assert_eq!(snapshot["content"], Value::Null);
            assert_eq!(snapshot["event_id"], Value::Null);
            assert_eq!(snapshot["origin_ts"], Value::Null);
        }
    }
    for account_id in accounts {
        store.delete_account_row(account_id).await.unwrap();
    }
}

/// Raw timeline redactions alone are not evidence. The SDK-pruned form updates
/// the shared state projection, including legacy retained content, independently
/// of which of the log or state writes happened first.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_redaction_reconciliation_and_replacements() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@metadata-redaction-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    for redaction_first in [false, true] {
        let room = format!("!metadata-redaction-{}:localhost", Uuid::new_v4());
        let event = format!("$state-{}:localhost", Uuid::new_v4());
        let mut state = RoomStateUpsert {
            account_id: account,
            room_id: &room,
            event_type: "m.room.power_levels",
            state_key: "",
            event_id: &event,
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({"ban": 50})),
        };
        if redaction_first {
            insert_redaction(&store, account, &room, 2, &event).await;
        }
        // Legacy state may already contain protected redacted fields. Never
        // withhold it solely because its evidence column is NULL.
        store.upsert_room_state(&state).await.unwrap();
        if !redaction_first {
            insert_redaction(&store, account, &room, 2, &event).await;
        }
        let app = read_app(store.clone());
        let path = format!("/v1/accounts/{account}/rooms/{room}/metadata");
        let (_, body) = get(&app, &path).await;
        assert_eq!(body["data"]["power_levels"]["redacted"], Value::Null);
        assert_eq!(body["data"]["power_levels"]["content"]["ban"], 50);
        assert_eq!(body["data"]["power_levels"]["status"], "available");
        assert!(store
            .reconcile_redacted_room_state(&state, Some("$confirmed:localhost"))
            .await
            .unwrap());
        assert!(!store
            .reconcile_redacted_room_state(&state, Some("$confirmed:localhost"))
            .await
            .unwrap());
        let (_, body) = get(&app, &path).await;
        assert_eq!(body["data"]["power_levels"]["redacted"], true);
        assert_eq!(
            body["data"]["power_levels"]["redaction_event_id"],
            "$confirmed:localhost"
        );
        assert_eq!(body["data"]["power_levels"]["content"]["ban"], 50);
        let row = store
            .room_state(account, &room, "m.room.power_levels", "")
            .await
            .unwrap()
            .unwrap();
        let rows = store
            .room_state_of_type(account, &room, "m.room.power_levels")
            .await
            .unwrap();
        assert_eq!(row.redacted, Some(true));
        assert_eq!(rows[0].content, row.content);
        assert_eq!(rows[0].redacted, row.redacted);
        // Deterministic redacted-then-marker-free replay cannot restore fields.
        state.content = Some(json!({"ban": 50, "invite": 99}));
        store.upsert_room_state(&state).await.unwrap();
        let (_, body) = get(&app, &path).await;
        assert_eq!(
            body["data"]["power_levels"]["content"]["invite"],
            Value::Null
        );
        let replacement = format!("$replacement-{}:localhost", Uuid::new_v4());
        state.event_id = &replacement;
        state.origin_ts = 3;
        state.content = Some(json!({"ban": 60}));
        store.upsert_room_state(&state).await.unwrap();
        let (_, body) = get(&app, &path).await;
        assert_eq!(body["data"]["power_levels"]["redacted"], Value::Null);
        assert_eq!(
            body["data"]["power_levels"]["redaction_event_id"],
            Value::Null
        );
        assert_eq!(body["data"]["power_levels"]["content"]["ban"], 60);
        // A repair read made before replacement cannot mark or modify its successor.
        state.event_id = &event;
        assert!(!store
            .reconcile_redacted_room_state(&state, Some("$confirmed:localhost"))
            .await
            .unwrap());
    }
    store.delete_account_row(account).await.unwrap();
}

/// SDK-observed redaction is separate from availability and survives replays,
/// reconnecting the store, and older state deliveries. Legacy rows stay unknown.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_observed_redaction_persistence() {
    let first_store = store().await;
    let account = first_store
        .upsert_account(
            &format!("@metadata-observed-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room = format!("!metadata-observed-{}:localhost", Uuid::new_v4());
    let mut state = RoomStateUpsert {
        account_id: account,
        room_id: &room,
        event_type: "m.room.power_levels",
        state_key: "",
        event_id: "$observed:localhost",
        sender: "@alice:localhost",
        origin_ts: 10,
        content: Some(json!({"ban": 50})),
    };
    first_store
        .upsert_room_state_with_redaction(
            &state,
            None,
            RoomStateRedaction::Redacted {
                event_id: Some("$redaction:localhost"),
            },
        )
        .await
        .unwrap();
    // An original or evidence-free replay of the same event cannot restore fields.
    state.content = Some(json!({"ban": 100, "invite": 99}));
    for _ in 0..2 {
        first_store
            .upsert_room_state_with_redaction(&state, None, RoomStateRedaction::Unknown)
            .await
            .unwrap();
    }
    drop(first_store);
    let reopened = store().await;
    let app = read_app(reopened.clone());
    let path = format!("/v1/accounts/{account}/rooms/{room}/metadata");
    let (_, body) = get(&app, &path).await;
    let levels = &body["data"]["power_levels"];
    assert_eq!(levels["redacted"], true);
    assert_eq!(levels["redaction_event_id"], "$redaction:localhost");
    assert_eq!(levels["status"], "available");
    assert_eq!(levels["content"]["ban"], 50);
    assert_eq!(levels["content"]["invite"], Value::Null);
    // A redaction without an ID is still known; empty content alone is not.
    state.event_type = "m.room.canonical_alias";
    state.content = Some(json!({}));
    reopened
        .upsert_room_state_with_redaction(
            &state,
            None,
            RoomStateRedaction::Redacted { event_id: None },
        )
        .await
        .unwrap();
    state.event_type = "m.room.encryption";
    reopened.upsert_room_state(&state).await.unwrap();
    let (_, body) = get(&app, &path).await;
    assert_eq!(body["data"]["aliases"]["redacted"], true);
    assert_eq!(body["data"]["aliases"]["redaction_event_id"], Value::Null);
    assert_eq!(body["data"]["aliases"]["status"], "available");
    assert_eq!(body["data"]["encryption"]["redacted"], Value::Null);
    // An older redacted event cannot mark a newer original replacement.
    state.event_type = "m.room.power_levels";
    state.event_id = "$replacement:localhost";
    state.origin_ts = 11;
    state.content = Some(json!({"ban": 60}));
    reopened
        .upsert_room_state_with_redaction(&state, None, RoomStateRedaction::Unknown)
        .await
        .unwrap();
    state.event_id = "$observed:localhost";
    state.origin_ts = 10;
    state.content = Some(json!({"ban": 50}));
    reopened
        .upsert_room_state_with_redaction(
            &state,
            None,
            RoomStateRedaction::Redacted {
                event_id: Some("$redaction:localhost"),
            },
        )
        .await
        .unwrap();
    let (_, body) = get(&app, &path).await;
    assert_eq!(body["data"]["power_levels"]["redacted"], Value::Null);
    assert_eq!(body["data"]["power_levels"]["content"]["ban"], 60);
    reopened.delete_account_row(account).await.unwrap();
}

/// Hostile stored content is withheld without poisoning independent fields.
/// Oversize is detected in SQL before content reaches the typed decoder.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_invalid_and_oversized_content() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@metadata-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!metadata-{}:localhost", Uuid::new_v4());
    for (event_type, content) in [
        (
            "m.room.canonical_alias",
            json!({"alt_aliases": ["#good:localhost", 42]}),
        ),
        (
            "m.room.encryption",
            json!({"algorithm": "m.megolm.v1.aes-sha2", "rotation_period_msgs": -1}),
        ),
        (
            "m.room.power_levels",
            json!({"events": {"m.room.name": "wrong"}}),
        ),
        (
            "m.room.server_acl",
            json!({"allow": ["*"], "org.example.large": "x".repeat(131073)}),
        ),
        ("m.room.guest_access", json!({"guest_access": "forbidden"})),
        ("m.room.history_visibility", json!(["world_readable"])),
    ] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type,
                state_key: "",
                event_id: &format!("${event_type}:localhost"),
                sender: "@alice:localhost",
                origin_ts: 1,
                content: Some(content),
            })
            .await
            .unwrap();
    }
    let rows = store
        .room_metadata_states(account_id, &room_id, &["m.room.server_acl"])
        .await
        .unwrap();
    let acl = rows
        .iter()
        .find(|row| row.state.event_type == "m.room.server_acl")
        .unwrap();
    assert!(acl.oversized);
    assert!(acl.state.content.is_none());
    let app = read_app(store.clone());
    let (_, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/metadata"),
    )
    .await;
    for key in ["aliases", "encryption", "power_levels"] {
        assert_eq!(body["data"][key]["status"], "partial");
        assert!(body["data"][key]["content"].is_object());
        assert!(!body["data"][key]["invalid_fields"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    assert_eq!(
        body["data"]["aliases"]["content"]["alt_aliases"],
        json!(["#good:localhost"])
    );
    assert_eq!(
        body["data"]["encryption"]["content"]["algorithm"],
        "m.megolm.v1.aes-sha2"
    );
    assert_eq!(
        body["data"]["encryption"]["content"]["rotation_period_msgs"],
        Value::Null
    );
    assert_eq!(body["data"]["history_visibility"]["status"], "invalid");
    assert_eq!(body["data"]["history_visibility"]["content"], Value::Null);
    let (_, info) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/info"),
    )
    .await;
    assert_eq!(
        body["data"]["encryption"]["content"]["algorithm"],
        info["data"]["encryption_algorithm"]
    );
    assert_eq!(body["data"]["server_acl"]["status"], "too_large");
    assert_eq!(body["data"]["server_acl"]["content"], Value::Null);
    assert_eq!(body["data"]["guest_access"]["status"], "available");
    assert_eq!(body["data"]["creation"]["status"], "unknown");
    assert!(serde_json::to_vec(&body).unwrap().len() < 4096);
    store.delete_account_row(account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_metadata_content_limit_boundary_and_auth() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@metadata-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!metadata-{}:localhost", Uuid::new_v4());
    let app = read_app(store.clone());
    let uri = format!("/v1/accounts/{account_id}/rooms/{room_id}/metadata");
    let (status, _) = request(&app, "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = request(&app, "GET", &uri, None, Some("Bearer invalid")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A legal compact ACL can exceed 64 KiB in PostgreSQL's spaced rendering.
    let content = json!({
        "allow": ["*"],
        "deny": (0..3600).map(|i| format!("s{i:010}.org")).collect::<Vec<_>>()
    });
    assert!(serde_json::to_vec(&content).unwrap().len() < 65536);
    let rendered_size: i32 =
        sqlx_core::query_scalar::query_scalar("SELECT octet_length($1::jsonb::text)")
            .bind(&content)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert!(rendered_size > 65536);
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.server_acl",
            state_key: "",
            event_id: "$large-valid-acl:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(content),
        })
        .await
        .unwrap();
    let (_, body) = get(&app, &uri).await;
    assert_eq!(body["data"]["server_acl"]["status"], "available");
    assert_eq!(
        body["data"]["server_acl"]["content"]["deny"]
            .as_array()
            .unwrap()
            .len(),
        3600
    );

    // Measure PostgreSQL's text representation rather than guessing the
    // difference between compact serde output and JSONB's spacing.
    let overhead: i32 =
        sqlx_core::query_scalar::query_scalar("SELECT octet_length($1::jsonb::text)")
            .bind(json!({"alt_aliases": [], "org.example.padding": ""}))
            .fetch_one(store.pool())
            .await
            .unwrap();
    for (size, expected) in [(131072, "available"), (131073, "too_large")] {
        let content = json!({
            "alt_aliases": [], "org.example.padding": "x".repeat((size - overhead) as usize)
        });
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type: "m.room.canonical_alias",
                state_key: "",
                event_id: &format!("$boundary-{size}:localhost"),
                sender: "@alice:localhost",
                origin_ts: size.into(),
                content: Some(content),
            })
            .await
            .unwrap();
        let (status, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["aliases"]["status"], expected);
    }
    store.delete_account_row(account_id).await.unwrap();
}

/// Progress failure must not remove the build/sync/management status surface.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn status_degrades_when_progress_pool_is_unavailable() {
    let store = Store::connect_with_config(&axon_core::DatabaseConfig {
        url: std::env::var("DATABASE_URL").unwrap(),
        max_connections: 1,
        timeouts: axon_core::DatabaseTimeouts {
            acquire_secs: 1,
            ..Default::default()
        },
    })
    .await
    .unwrap();
    let held = store.status_pool().acquire().await.unwrap();
    let app = read_app(store);
    let (status, _, json) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        request_parts(&app, "GET", "/v1/status", None, Some(&bearer())),
    )
    .await
    .expect("bounded status response");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["data"]["backfill"]["progress_available"], false);
    assert_eq!(json["data"]["backfill"]["accounts"], json!([]));
    assert_eq!(json["data"]["history_gaps"]["available"], false);
    assert_eq!(json["data"]["history_gaps"]["open"], 0);
    assert_eq!(json["data"]["history_verify"]["available"], false);
    assert_eq!(json["data"]["history_verify"]["rooms_pending"], 0);
    for field in ["build", "sync", "homeservers", "management", "push"] {
        assert!(json["data"].get(field).is_some(), "missing {field}");
    }
    drop(held);
    let (status, _, json) = request_parts(&app, "GET", "/v1/status", None, Some(&bearer())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["data"]["backfill"]["progress_available"], true);
    assert_eq!(json["data"]["history_gaps"]["available"], true);
    for field in ["open", "parked", "awaiting_batch", "events_recovered"] {
        assert!(
            json["data"]["history_gaps"][field].is_number(),
            "history_gaps.{field}"
        );
    }
    assert_eq!(json["data"]["history_verify"]["available"], true);
    for field in [
        "rooms_pending",
        "rooms_held",
        "rooms_parked",
        "rooms_timed_out",
        "rooms_not_joined",
        "rooms_complete",
        "events_recovered",
    ] {
        assert!(
            json["data"]["history_verify"][field].is_number(),
            "history_verify.{field}"
        );
    }
}

/// The homeserver load gates' in-memory state reaches `/v1/status` (ADR 0122),
/// with each breaker state's timestamps present only where they mean something.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn status_reports_homeserver_gates() {
    use axon_api::{HomeserverBreakerSnapshot, HomeserverGateSnapshot, HomeserverStatusProvider};
    use std::time::{Duration, UNIX_EPOCH};

    struct Gates;
    impl HomeserverStatusProvider for Gates {
        fn snapshot(&self) -> Vec<HomeserverGateSnapshot> {
            let at = |ms| UNIX_EPOCH + Duration::from_millis(ms);
            let gate = |homeserver: &str, breaker| HomeserverGateSnapshot {
                homeserver: homeserver.to_owned(),
                limit: 0,
                active: 0,
                held: 2,
                waiting: 3,
                oldest_wait: Some(Duration::from_millis(1500)),
                breaker,
            };
            vec![
                gate(
                    "https://a.example.org:443",
                    HomeserverBreakerSnapshot::Open {
                        opened_at: at(1_700_000_000_000),
                        next_probe_at: at(1_700_000_900_000),
                    },
                ),
                gate(
                    "https://b.example.org:443",
                    HomeserverBreakerSnapshot::Probing {
                        opened_at: at(1_700_000_000_000),
                    },
                ),
                HomeserverGateSnapshot {
                    limit: 2,
                    held: 0,
                    waiting: 0,
                    oldest_wait: None,
                    ..gate(
                        "https://c.example.org:443",
                        HomeserverBreakerSnapshot::Closed,
                    )
                },
            ]
        }
    }

    let app = axon_api::router(read_state(store().await).with_homeserver_status(Arc::new(Gates)));
    let (status, _, json) = request_parts(&app, "GET", "/v1/status", None, Some(&bearer())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        json["data"]["homeservers"],
        json!([
            {
                "homeserver": "https://a.example.org:443",
                "limit": 0, "active": 0, "held": 2, "waiting": 3, "oldest_wait_ms": 1500,
                "breaker": "open",
                "breaker_opened_at_ms": 1_700_000_000_000_i64,
                "next_probe_at_ms": 1_700_000_900_000_i64,
            },
            {
                "homeserver": "https://b.example.org:443",
                "limit": 0, "active": 0, "held": 2, "waiting": 3, "oldest_wait_ms": 1500,
                "breaker": "probing",
                "breaker_opened_at_ms": 1_700_000_000_000_i64,
                "next_probe_at_ms": null,
            },
            {
                "homeserver": "https://c.example.org:443",
                "limit": 2, "active": 0, "held": 0, "waiting": 0, "oldest_wait_ms": null,
                "breaker": "closed",
                "breaker_opened_at_ms": null,
                "next_probe_at_ms": null,
            },
        ])
    );
}

/// The optional label survives both aggregate projections without changing the
/// reaction key, counts, sender deduplication, redaction, or account/room scope.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn custom_reaction_shortcodes_api() {
    let store = store().await;
    let account_id = store
        .upsert_account(
            &format!("@shortcodes-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!shortcodes-{}:localhost", Uuid::new_v4());
    let msg = insert_message(&store, account_id, &room_id, 1000, "labels").await;
    let cases = vec![
        (
            "mxc://hs/stable",
            json!({"shortcode": ":stable:"}),
            Some(":stable:".to_owned()),
        ),
        (
            "mxc://hs/unstable",
            json!({"com.beeper.reaction.shortcode": ":beeper:"}),
            Some(":beeper:".to_owned()),
        ),
        (
            "mxc://hs/both",
            json!({"shortcode": ":stable:", "com.beeper.reaction.shortcode": ":other:"}),
            Some(":stable:".to_owned()),
        ),
        (
            "mxc://hs/fallback",
            json!({"shortcode": 12, "com.beeper.reaction.shortcode": ":valid:"}),
            Some(":valid:".to_owned()),
        ),
        ("mxc://hs/missing", json!({}), None),
        ("mxc://hs/null", json!({"shortcode": null}), None),
        (
            "mxc://hs/object",
            json!({"shortcode": {"name": "bad"}}),
            None,
        ),
        ("mxc://hs/empty", json!({"shortcode": ""}), None),
        ("mxc://hs/blank", json!({"shortcode": "  "}), None),
        ("mxc://hs/control", json!({"shortcode": "bad\nname"}), None),
        (
            "mxc://hs/c1-control",
            json!({"shortcode": "bad\u{0085}name"}),
            None,
        ),
        (
            "mxc://hs/c1-end",
            json!({"shortcode": "bad\u{009f}name"}),
            None,
        ),
        (
            "mxc://hs/unicode-blank",
            json!({"shortcode": "\u{00a0}\u{2003}\u{feff}"}),
            None,
        ),
        (
            "mxc://hs/unicode-trim",
            json!({"shortcode": "\u{00a0}:trimmed:\u{3000}"}),
            Some(":trimmed:".to_owned()),
        ),
        (
            "mxc://hs/c1-fallback",
            json!({"shortcode": "bad\u{0085}name", "com.beeper.reaction.shortcode": ":safe:"}),
            Some(":safe:".to_owned()),
        ),
        (
            "mxc://hs/oversized",
            json!({"shortcode": "x".repeat(101)}),
            None,
        ),
        (
            "mxc://hs/multibyte",
            json!({"shortcode": "é".repeat(51)}),
            None,
        ),
        (
            "mxc://hs/boundary",
            json!({"shortcode": "é".repeat(50)}),
            Some("é".repeat(50)),
        ),
        ("👍", json!({"shortcode": ":pretend:"}), None),
        (
            "mxc://hs/nested/path",
            json!({"shortcode": ":pretend:"}),
            None,
        ),
    ];
    for (key, content, _) in &cases {
        insert_relation(
            &store,
            account_id,
            &room_id,
            "@alice:localhost",
            2000,
            "m.reaction",
            content.clone(),
            json!({"rel_type": "m.annotation", "event_id": msg, "key": key}),
        )
        .await;
    }
    let conflict_key = "mxc://hs/conflict";
    let first = insert_relation(
        &store,
        account_id,
        &room_id,
        "@alice:localhost",
        2001,
        "m.reaction",
        json!({"com.beeper.reaction.shortcode": ":alice:"}),
        json!({"rel_type": "m.annotation", "event_id": msg, "key": conflict_key}),
    )
    .await;
    let second = insert_relation(
        &store,
        account_id,
        &room_id,
        "@bob:localhost",
        2001,
        "m.reaction",
        json!({"shortcode": ":bob:"}),
        json!({"rel_type": "m.annotation", "event_id": msg, "key": conflict_key}),
    )
    .await;
    // Other rooms and other accounts must never contribute a name or a sender.
    let foreign = store
        .upsert_account(
            &format!("@foreign-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    for (account, room) in [
        (foreign, room_id.clone()),
        (account_id, format!("!other-{}:localhost", Uuid::new_v4())),
    ] {
        insert_relation(
            &store,
            account,
            &room,
            "@mallory:localhost",
            1,
            "m.reaction",
            json!({"shortcode": ":wrong:"}),
            json!({"rel_type": "m.annotation", "event_id": msg, "key": conflict_key}),
        )
        .await;
    }
    // The existing smallest-event-id representative wins for duplicate
    // (sender, key) pairs, even if another duplicate is older and has a label.
    let duplicate_key = "mxc://hs/duplicate";
    for (id, label, ts) in [
        ("$shortcode-a", None, 2500),
        ("$shortcode-z", Some(":duplicate:"), 1900),
    ] {
        let relation = json!({"rel_type": "m.annotation", "event_id": msg, "key": duplicate_key});
        let content = json!({"m.relates_to": relation, "shortcode": label});
        store
            .upsert_event(&NewEvent {
                account_id,
                event_id: id,
                room_id: &room_id,
                sender: "@dupe:localhost",
                origin_ts: ts,
                event_type: "m.reaction",
                content: Some(content.clone()),
                raw_event: json!({"type": "m.reaction", "content": content}),
                megolm_session_id: None,
                redacts: None,
                relates_to: Some(relation),
                decrypted_body_text: None,
            })
            .await
            .unwrap();
    }
    let app = read_app(store.clone());
    let reactions_url = format!("/v1/accounts/{account_id}/events/{msg}/reactions");
    let (status, response) = get(&app, &reactions_url).await;
    assert_eq!(status, StatusCode::OK);
    let tally = &response["data"];
    for (key, _, expected) in &cases {
        assert_eq!(tally[key]["count"], 1);
        assert_eq!(tally[key]["senders"], json!(["@alice:localhost"]));
        assert_eq!(
            tally[key]["shortcode"].as_str(),
            expected.as_deref(),
            "{key}"
        );
        if expected.is_none() {
            assert!(
                tally[key].get("shortcode").is_none(),
                "absent, not required or null"
            );
        }
    }
    assert_eq!(tally[duplicate_key]["count"], 1);
    assert!(tally[duplicate_key].get("shortcode").is_none());
    let (winner, expected, remaining) = if first < second {
        (&first, ":alice:", ":bob:")
    } else {
        (&second, ":bob:", ":alice:")
    };
    assert_eq!(tally[conflict_key]["shortcode"], expected);
    assert_eq!(tally[conflict_key]["count"], 2);
    // Single-event and room timeline reads use the shared timeline projection.
    for url in [
        format!("/v1/accounts/{account_id}/rooms/{room_id}/timeline"),
        format!("/v1/accounts/{account_id}/events/{msg}"),
    ] {
        let (status, value) = get(&app, &url).await;
        assert_eq!(status, StatusCode::OK);
        let event = if url.ends_with("/timeline") {
            &value["data"]["events"][0]
        } else {
            &value["data"]
        };
        assert_eq!(&event["reactions"], tally);
    }
    insert_redaction(&store, account_id, &room_id, 2999, "$shortcode-a").await;
    let (_, duplicate_after) = get(&app, &reactions_url).await;
    assert_eq!(
        duplicate_after["data"][duplicate_key]["shortcode"],
        ":duplicate:"
    );
    assert_eq!(duplicate_after["data"][duplicate_key]["count"], 1);
    insert_redaction(&store, account_id, &room_id, 3000, winner).await;
    let (_, after) = get(&app, &reactions_url).await;
    assert_eq!(after["data"][conflict_key]["shortcode"], remaining);
    assert_eq!(after["data"][conflict_key]["count"], 1);
    let (_, after_event) = get(&app, &format!("/v1/accounts/{account_id}/events/{msg}")).await;
    assert_eq!(after_event["data"]["reactions"], after["data"]);
    // Thread messages use the same projection, so labels must survive there too.
    let reply = insert_relation(
        &store,
        account_id,
        &room_id,
        "@alice:localhost",
        4000,
        "m.room.message",
        json!({"msgtype": "m.text", "body": "thread labels"}),
        json!({"rel_type": "m.thread", "event_id": msg}),
    )
    .await;
    insert_relation(
        &store,
        account_id,
        &room_id,
        "@bob:localhost",
        4001,
        "m.reaction",
        json!({"shortcode": ":thread:"}),
        json!({"rel_type": "m.annotation", "event_id": reply, "key": "mxc://hs/thread"}),
    )
    .await;
    let (_, thread) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/threads/{msg}/timeline"),
    )
    .await;
    assert_eq!(
        thread["data"]["events"][0]["reactions"]["mxc://hs/thread"]["shortcode"],
        ":thread:"
    );
    // The label must not escape the existing oldest-1000-pair aggregate cap.
    let capped = insert_message(&store, account_id, &room_id, 5000, "capped labels").await;
    for i in 0..1001 {
        insert_relation(
            &store,
            account_id,
            &room_id,
            &format!("@cap-{i}:localhost"),
            5001 + i,
            "m.reaction",
            if i == 1000 {
                json!({"shortcode": ":outside-cap:"})
            } else {
                json!({})
            },
            json!({"rel_type": "m.annotation", "event_id": capped, "key": "mxc://hs/capped"}),
        )
        .await;
    }
    let (_, capped_tally) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{capped}/reactions"),
    )
    .await;
    assert_eq!(capped_tally["data"]["mxc://hs/capped"]["count"], 1000);
    assert!(capped_tally["data"]["mxc://hs/capped"]
        .get("shortcode")
        .is_none());
    let (_, capped_event) = get(&app, &format!("/v1/accounts/{account_id}/events/{capped}")).await;
    assert_eq!(capped_event["data"]["reactions"], capped_tally["data"]);
    for account in [account_id, foreign] {
        sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
            .bind(account)
            .execute(store.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn encryption_recovery_route_enforces_step_up_and_keeps_secrets_out_of_errors() {
    use axon_api::AuthedToken;
    use axum::http::header;
    use chrono::{Duration, Utc};

    let store = store().await;
    let account_id = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account_id}/encryption/recovery");
    let post = |body: Value| {
        Request::post(&uri)
            .header(header::AUTHORIZATION, bearer())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let app = lifecycle_app(store.clone(), Arc::new(StubLifecycle::ok(account_id)));
    let response = app
        .clone()
        .oneshot(post(json!({"action":"setup"})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["data"]["recovery_key"], "fixture-key");

    let response = app
        .clone()
        .oneshot(post(json!({"action":"prepare_reset"})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(response.headers()[header::RETRY_AFTER], "12");

    let rejected = "rejected-secret-fixture";
    let response = app.oneshot(post(json!({"action":rejected}))).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains(rejected));

    let (live, _) = tokio::sync::broadcast::channel(16);
    let stale = axon_api::router(AppState::new(
        store,
        live,
        Arc::new(StubSender::ok("$unused:localhost")),
        Arc::new(StubLifecycle::ok(account_id)),
        Arc::new(StubVerification::ok("$unused-flow")),
        Arc::new(StubTrust::ok()),
        Arc::new(StubDeviceList::ok()),
        Arc::new(StubTokenVerifier::ok().verifying_as(AuthedToken {
            id: Uuid::new_v4(),
            expires_at: Some(Utc::now() + Duration::minutes(20)),
            authenticated_at: Some(Utc::now() - Duration::minutes(11)),
            oauth_identity_id: Some(Uuid::new_v4()),
            session_id: Uuid::new_v4(),
        })),
        Arc::new(StubMediaProxy),
        None,
    ));
    let response = stale
        .oneshot(post(json!({"action":"setup"})))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "recent_sign_in_required");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn backup_coverage_reports_and_ties_a_reset_to_its_revision() {
    use axum::http::header;

    let store = store().await;
    let account_id = Uuid::new_v4();
    let request = |method: &str, path: &str, body: Value| {
        Request::builder()
            .method(method)
            .uri(format!("/v1/accounts/{account_id}/{path}"))
            .header(header::AUTHORIZATION, bearer())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let answer = |app: axum::Router, request: Request<Body>| async move {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };
    let app = lifecycle_app(store.clone(), Arc::new(StubLifecycle::ok(account_id)));

    let read = request("GET", "backup/coverage", Value::Null);
    let (status, body) = answer(app.clone(), read).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        json!({
            "revision": "fixture-revision",
            "outcome": "keys_at_risk",
            "complete": false,
            "versions_complete": true,
            "can_import": true,
            "versions": [
                {
                    "version": "2", "total": 5, "comparison": "decrypted",
                    "covered": 4, "missing": 1, "narrower": 0, "unverified": 0,
                    "importable": true,
                    "rooms": [{"room_id": "!room:localhost", "missing": 1, "narrower": 0}]
                },
                {
                    "version": "1", "total": 5, "comparison": "none",
                    "unreadable_reason": "too_large",
                    "covered": 0, "missing": 0, "narrower": 0, "unverified": 5,
                    "importable": false, "rooms": []
                }
            ]
        })
    );

    let import = request("POST", "backup/import", Value::Null);
    let (status, body) = answer(app.clone(), import).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["imported"], 2);
    assert_eq!(body["data"]["failed"], 1);
    assert_eq!(body["data"]["coverage"]["revision"], "fixture-revision");

    for (revision, expected, code) in [
        ("fixture-revision", StatusCode::OK, Value::Null),
        ("older", StatusCode::CONFLICT, json!("backup_changed")),
        (
            "unreadable",
            StatusCode::BAD_GATEWAY,
            json!("backup_check_failed"),
        ),
    ] {
        let body = json!({"action": "prepare_reset", "backup_revision": revision});
        let reset = request("POST", "encryption/recovery", body);
        let (status, body) = answer(app.clone(), reset).await;
        assert_eq!(status, expected);
        assert_eq!(body["error"]["code"], code);
    }

    let body = json!({"action": "authenticate", "flow_id": Uuid::nil()});
    let (status, body) = answer(app, request("POST", "encryption/recovery", body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "approval_not_received");

    let failing = StubLifecycle::recover_failing(RecoverOutcome::Internal);
    let app = lifecycle_app(store, Arc::new(failing));
    let read = request("GET", "backup/coverage", Value::Null);
    let (status, _) = answer(app.clone(), read).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let import = request("POST", "backup/import", Value::Null);
    let (status, _) = answer(app, import).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}
