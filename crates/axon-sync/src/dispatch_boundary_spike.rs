//! SDK dispatch-boundary spike for asynchronous media send (issue 1260,
//! ADR 0143 § 2 and § 4).
//!
//! These tests drive the vendored matrix-sdk's `prepare()` and
//! `TransmitGuard` (see `crates/third-party/README.md`) against a loopback
//! homeserver. They establish what the asynchronous send worker (issue 1185)
//! will rely on:
//!
//! - Preparation (joined check, member sync, key query, room-key share,
//!   encryption) finishes before the guard runs, and a preparation failure
//!   never reaches the guard or the event `PUT`.
//! - The guard runs for the serialized room-event `PUT` only, and a failed
//!   marker write keeps that request away from the transport.
//! - Preparation reports the encryption decision it used, including for a
//!   room that became encrypted after the media were uploaded.
//! - A lost or ambiguous response, with or without the SDK's own retries,
//!   produces exactly one event `PUT`; an `M_UNKNOWN_TOKEN` rejection is the
//!   only case that transmits again, with the same transaction ID.
//!
//! `DispatchGuard` and `dispatch` are a prototype of the worker's boundary,
//! with an in-memory marker standing in for the PostgreSQL record. The
//! boundary itself is [`crate::media_attempt`] (issue 1463), whose tests
//! share this module's loopback homeserver.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::{RequestConfig, SyncSettings};
use matrix_sdk::ruma::events::AnyMessageLikeEventContent;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedEventId, RoomId, TransactionId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::transmit_guard::{
    TransmitAttempt, TransmitGuard, TransmitGuardError, TransmitReason,
};
use matrix_sdk::{BoxFuture, Client, HttpError, Room, SessionMeta, SessionTokens};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::gateway::fresh_room_encryption;

pub(crate) const ROOM: &str = "!room:localhost";
pub(crate) const USER: &str = "@sender:localhost";

/// How the loopback homeserver answers one room-event `PUT`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PutReply {
    Ok,
    /// `401 M_UNKNOWN_TOKEN`: an explicit rejection of the access token.
    UnknownToken,
    /// `403 M_FORBIDDEN`: an explicit rejection of the event.
    Forbidden,
    /// `502` from a proxy: the event may or may not have been stored.
    BadGateway,
    /// Store the event, then answer too late for the client's timeout.
    StoreThenStall,
    /// Store the event, then answer with a 4xx, as when a reverse proxy gives
    /// up after forwarding the request: an HTML page, or a Matrix error body
    /// with this `errcode`.
    StoreThenClientError(StatusCode, Option<&'static str>),
}

/// A homeserver that records every request, in order, alongside every guard
/// decision.
#[derive(Debug, Default)]
pub(crate) struct Homeserver {
    pub(crate) log: Mutex<Vec<String>>,
    /// Sync responses, served in order; the last one repeats.
    pub(crate) syncs: Mutex<VecDeque<Value>>,
    /// Replies for successive event `PUT`s; `Ok` once exhausted.
    pub(crate) puts: Mutex<VecDeque<PutReply>>,
    /// Simulate another request refreshing the session while a PUT is in flight.
    refresh_before_rejection: Mutex<Option<Client>>,
    /// Transaction IDs of stored events.
    pub(crate) stored: Mutex<Vec<String>>,
    /// The room's `m.room.encryption` content as the homeserver holds it,
    /// whatever the SDK's cache says. `None` answers `M_NOT_FOUND`.
    pub(crate) encryption_state: Mutex<Option<Value>>,
    pub(crate) fail_members: AtomicBool,
    /// Media uploads: their `Content-Type` and length, in order.
    pub(crate) uploads: Mutex<Vec<(String, usize)>>,
    /// Replies for successive media uploads; `Ok` once exhausted.
    pub(crate) upload_replies: Mutex<VecDeque<UploadReply>>,
    /// Set as the room's encryption state when the first upload arrives, as
    /// if encryption were enabled while the media were uploading.
    pub(crate) encrypt_on_upload: Mutex<Option<Value>>,
    /// Answer the encryption-state lookup with a server error.
    pub(crate) fail_encryption_lookup: AtomicBool,
}

/// How the loopback homeserver answers one media upload.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UploadReply {
    /// `413 M_TOO_LARGE`.
    TooLarge,
    /// Answer after this long.
    Delay(Duration),
}

impl Homeserver {
    pub(crate) fn record(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    pub(crate) fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    pub(crate) fn event_puts(&self) -> Vec<String> {
        self.log()
            .into_iter()
            .filter(|line| line.starts_with("PUT ") && line.contains("/send/"))
            .collect()
    }

    pub(crate) fn position(&self, prefix: &str) -> Option<usize> {
        self.log().iter().position(|line| line.starts_with(prefix))
    }

    async fn handle(&self, method: Method, uri: Uri, headers: HeaderMap, body: usize) -> Response {
        let path = uri.path().to_owned();
        let token = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .trim_start_matches("Bearer ")
            .to_owned();
        self.record(format!("{method} {path} token={token}"));

        if path.ends_with("/media/v3/upload") {
            let content_type = headers
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let n = {
                let mut uploads = self.uploads.lock().unwrap();
                uploads.push((content_type, body));
                uploads.len()
            };
            if let Some(content) = self.encrypt_on_upload.lock().unwrap().take() {
                *self.encryption_state.lock().unwrap() = Some(content);
            }
            let reply = self.upload_replies.lock().unwrap().pop_front();
            match reply {
                Some(UploadReply::TooLarge) => {
                    return matrix_error(StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE", "big");
                }
                Some(UploadReply::Delay(delay)) => tokio::time::sleep(delay).await,
                None => {}
            }
            return json_response(
                StatusCode::OK,
                json!({ "content_uri": format!("mxc://localhost/upload{n}") }),
            );
        }
        if path.ends_with("/media/config") {
            return json_response(StatusCode::OK, json!({ "m.upload.size": 1u64 << 30 }));
        }
        if path.ends_with("/sync") {
            let mut syncs = self.syncs.lock().unwrap();
            let body = if syncs.len() > 1 {
                syncs.pop_front().unwrap()
            } else {
                syncs
                    .front()
                    .cloned()
                    .unwrap_or_else(|| json!({"next_batch": "s"}))
            };
            return json_response(StatusCode::OK, body);
        }
        if path.ends_with("/members") {
            if self.fail_members.load(Ordering::SeqCst) {
                return matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", "down");
            }
            return json_response(StatusCode::OK, json!({ "chunk": [member_event()] }));
        }
        if path.ends_with("/keys/query") {
            return json_response(
                StatusCode::OK,
                json!({ "device_keys": { USER: {} }, "failures": {} }),
            );
        }
        if path.ends_with("/keys/upload") {
            return json_response(
                StatusCode::OK,
                json!({ "one_time_key_counts": { "signed_curve25519": 50 } }),
            );
        }
        if path.ends_with("/refresh") {
            return json_response(
                StatusCode::OK,
                json!({ "access_token": "token-2", "refresh_token": "refresh-2" }),
            );
        }
        if method == Method::PUT && path.contains("/send/") {
            let txn = path.rsplit('/').next().unwrap_or_default().to_owned();
            let reply = self
                .puts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(PutReply::Ok);
            return match reply {
                PutReply::Ok => {
                    self.stored.lock().unwrap().push(txn.clone());
                    json_response(StatusCode::OK, json!({ "event_id": format!("$ev-{txn}") }))
                }
                PutReply::UnknownToken => {
                    let client = self.refresh_before_rejection.lock().unwrap().take();
                    if let Some(client) = client {
                        client.refresh_access_token().await.unwrap();
                    }
                    matrix_error(StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN", "expired")
                }
                PutReply::Forbidden => matrix_error(StatusCode::FORBIDDEN, "M_FORBIDDEN", "no"),
                PutReply::BadGateway => (StatusCode::BAD_GATEWAY, "bad gateway").into_response(),
                PutReply::StoreThenStall => {
                    self.stored.lock().unwrap().push(txn.clone());
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    json_response(StatusCode::OK, json!({ "event_id": format!("$ev-{txn}") }))
                }
                PutReply::StoreThenClientError(status, errcode) => {
                    self.stored.lock().unwrap().push(txn.clone());
                    match errcode {
                        Some(errcode) => matrix_error(status, errcode, "timed out"),
                        None => (status, "<html><body>proxy error</body></html>").into_response(),
                    }
                }
            };
        }
        if path.contains("/state/m.room.encryption") {
            if self.fail_encryption_lookup.load(Ordering::SeqCst) {
                return matrix_error(StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN", "down");
            }
            return match self.encryption_state.lock().unwrap().clone() {
                Some(content) => json_response(StatusCode::OK, content),
                None => matrix_error(StatusCode::NOT_FOUND, "M_NOT_FOUND", "no state"),
            };
        }
        // Account data, push rules, filters and the like.
        matrix_error(StatusCode::NOT_FOUND, "M_NOT_FOUND", "not here")
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn matrix_error(status: StatusCode, errcode: &str, error: &str) -> Response {
    json_response(status, json!({ "errcode": errcode, "error": error }))
}

fn state_event(kind: &str, state_key: &str, content: Value, id: &str) -> Value {
    json!({
        "type": kind,
        "state_key": state_key,
        "content": content,
        "sender": USER,
        "event_id": id,
        "origin_server_ts": 1,
    })
}

fn member_event() -> Value {
    state_event(
        "m.room.member",
        USER,
        json!({ "membership": "join" }),
        "$member",
    )
}

pub(crate) fn encryption_event() -> Value {
    state_event(
        "m.room.encryption",
        "",
        json!({ "algorithm": "m.megolm.v1.aes-sha2" }),
        "$encryption",
    )
}

pub(crate) fn joined_room_sync(batch: &str, state: Vec<Value>) -> Value {
    json!({
        "next_batch": batch,
        "rooms": { "join": { ROOM: {
            "state": { "events": state },
            "timeline": { "events": [], "limited": false },
            "summary": { "m.joined_member_count": 1, "m.invited_member_count": 0 },
        }}},
    })
}

pub(crate) fn initial_state(encrypted: bool) -> Vec<Value> {
    let mut state = vec![
        state_event("m.room.create", "", json!({ "creator": USER }), "$create"),
        member_event(),
    ];
    if encrypted {
        state.push(encryption_event());
    }
    state
}

/// A client, logged in with a refresh token, that has synced `syncs[0]`.
pub(crate) async fn synced_client(homeserver: &Arc<Homeserver>, syncs: Vec<Value>) -> Client {
    *homeserver.syncs.lock().unwrap() = syncs.into();
    let served = Arc::clone(homeserver);
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let served = Arc::clone(&served);
            // The body is read before the answer, as a homeserver would, so
            // a streamed upload is never answered early.
            async move { served.handle(method, uri, headers, body.len()).await }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = Client::builder()
        .homeserver_url(format!("http://{address}"))
        .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
        .handle_refresh_tokens()
        .request_config(RequestConfig::new().disable_retry())
        .build()
        .await
        .unwrap();
    client
        .matrix_auth()
        .restore_session(
            MatrixSession {
                meta: SessionMeta {
                    user_id: USER.parse().unwrap(),
                    device_id: "SENDERDEV".into(),
                },
                tokens: SessionTokens {
                    access_token: "token-1".into(),
                    refresh_token: Some("refresh-1".into()),
                },
            },
            RoomLoadSettings::default(),
        )
        .await
        .unwrap();
    client
        .sync_once(SyncSettings::default().timeout(Duration::ZERO))
        .await
        .unwrap();
    client
}

pub(crate) fn room(client: &Client) -> Room {
    client.get_room(<&RoomId>::try_from(ROOM).unwrap()).unwrap()
}

fn media_content() -> Raw<AnyMessageLikeEventContent> {
    Raw::new(&json!({
        "msgtype": "m.file",
        "body": "report.pdf",
        "url": "mxc://localhost/plain",
    }))
    .unwrap()
    .cast_unchecked()
}

/// The prototype's durable marker for one send attempt.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Marker {
    #[default]
    NotDispatched,
    Dispatched,
}

/// Prototype of the worker's guard (ADR 0143 § 2).
///
/// The first transmission commits the marker; nothing reaches the transport
/// if that write fails. A resend after `M_UNKNOWN_TOKEN` follows an explicit
/// rejection and may proceed under the existing marker. Any other further
/// transmission follows an unknown outcome and is refused. Logout refuses even
/// the resend.
#[derive(Debug)]
struct DispatchGuard {
    homeserver: Arc<Homeserver>,
    marker: Mutex<Marker>,
    fail_marker_write: AtomicBool,
    /// Logout has begun: no new event request, including an auth resend.
    logout_started: AtomicBool,
    /// A relaxed policy that lets the SDK retry. ADR 0143 refuses every
    /// `Retry`; tests set this to show what `classify` must do if a worker
    /// ever allows one.
    allow_retries: AtomicBool,
    /// Whether this guard has allowed any `Retry`, so a transmission of
    /// unknown outcome may precede a later explicit rejection.
    retry_allowed: AtomicBool,
}

impl DispatchGuard {
    fn new(homeserver: &Arc<Homeserver>) -> Arc<Self> {
        Arc::new(Self {
            homeserver: Arc::clone(homeserver),
            marker: Mutex::default(),
            fail_marker_write: AtomicBool::new(false),
            logout_started: AtomicBool::new(false),
            allow_retries: AtomicBool::new(false),
            retry_allowed: AtomicBool::new(false),
        })
    }

    fn marker(&self) -> Marker {
        *self.marker.lock().unwrap()
    }

    fn retry_allowed(&self) -> bool {
        self.retry_allowed.load(Ordering::SeqCst)
    }

    fn decide(&self, attempt: &TransmitAttempt) -> Result<(), TransmitGuardError> {
        if attempt.method != Method::PUT || !attempt.path.contains("/send/") {
            return Err(format!("not a room event request: {}", attempt.path).into());
        }
        let mut marker = self.marker.lock().unwrap();
        match (attempt.reason, *marker) {
            (TransmitReason::Initial, Marker::NotDispatched) => {
                if self.fail_marker_write.load(Ordering::SeqCst) {
                    return Err("marker write failed".into());
                }
                *marker = Marker::Dispatched;
                Ok(())
            }
            (TransmitReason::AuthResend, Marker::Dispatched) => {
                if self.logout_started.load(Ordering::SeqCst) {
                    return Err("logout began".into());
                }
                Ok(())
            }
            (TransmitReason::Retry, Marker::Dispatched)
                if self.allow_retries.load(Ordering::SeqCst) =>
            {
                self.retry_allowed.store(true, Ordering::SeqCst);
                Ok(())
            }
            (reason, state) => Err(format!("refusing {reason:?} with marker {state:?}").into()),
        }
    }
}

impl TransmitGuard for DispatchGuard {
    fn before_transmit(
        &self,
        attempt: TransmitAttempt,
    ) -> BoxFuture<'_, Result<(), TransmitGuardError>> {
        Box::pin(async move {
            let decision = self.decide(&attempt);
            self.homeserver.record(format!(
                "GUARD {:?} {} {} -> {}",
                attempt.reason,
                attempt.method,
                attempt.path,
                if decision.is_ok() { "allow" } else { "refuse" },
            ));
            decision
        })
    }
}

/// How the prototype worker settles one attempt.
#[derive(Debug, PartialEq, Eq)]
enum Settled {
    Sent(OwnedEventId),
    /// Nothing reached the event endpoint; the attempt may be retried.
    PreDispatchFailure,
    /// The room is encrypted but the media were uploaded as plaintext:
    /// re-upload as ciphertext and prepare again before any marker.
    EncryptionMismatch {
        event_encrypted: bool,
    },
    /// Preparation reported plaintext for a room known to be encrypted. Fail
    /// before dispatch and keep the media encrypted; never downgrade.
    EncryptionDowngrade,
    /// The homeserver explicitly refused the event.
    Rejected,
    /// The event may have been stored; never send it again.
    OutcomeUnknown,
}

/// ADR 0143 § 4: the prepared event, the media and everything known about the
/// room's encryption must agree before the marker.
///
/// `known_encrypted` is positive evidence from any source: the upload-time
/// reading or a fresh homeserver lookup. Encryption cannot be disabled, so
/// preparation reporting plaintext after any of it is a downgrade.
fn check_encryption(
    media_encrypted: bool,
    known_encrypted: bool,
    prepared_encrypted: bool,
) -> Result<(), Settled> {
    // A ciphertext upload is itself the reading that the room is encrypted.
    if (known_encrypted || media_encrypted) && !prepared_encrypted {
        return Err(Settled::EncryptionDowngrade);
    }
    if prepared_encrypted != media_encrypted {
        return Err(Settled::EncryptionMismatch {
            event_encrypted: prepared_encrypted,
        });
    }
    Ok(())
}

/// The worker's dispatch step: look up the room's encryption afresh, prepare,
/// check the encryption decision against the media and that evidence, then
/// send behind the guard.
async fn dispatch(
    room: &Room,
    guard: &Arc<DispatchGuard>,
    media_encrypted: bool,
    txn_id: &TransactionId,
    config: RequestConfig,
) -> Settled {
    // The SDK's own reading reuses a cached `NotEncrypted`, as the upload did,
    // so two stale readings would agree. The fresh lookup persists positive
    // evidence where preparation reads it, and is the evidence checked below.
    let known_encrypted = match media_encrypted {
        true => true,
        false => match fresh_room_encryption(room, Uuid::nil()).await {
            Ok(encrypted) => encrypted,
            Err(_) => return Settled::PreDispatchFailure,
        },
    };
    let prepared = match room
        .send_raw("m.room.message", media_content())
        .with_transaction_id(txn_id)
        .with_request_config(config)
        .prepare()
        .await
    {
        Ok(prepared) => prepared,
        Err(_) => return Settled::PreDispatchFailure,
    };
    assert_eq!(prepared.transaction_id(), txn_id);
    if let Err(settled) =
        check_encryption(media_encrypted, known_encrypted, prepared.is_encrypted())
    {
        return settled;
    }

    let shared: matrix_sdk::transmit_guard::SharedTransmitGuard = guard.clone();
    match prepared.with_transmit_guard(shared).await {
        Ok(result) => Settled::Sent(result.response.event_id),
        Err(matrix_sdk::Error::Http(error)) => {
            classify(&error, guard.marker(), guard.retry_allowed())
        }
        // Errors from the send step that are not HTTP errors cannot have
        // reached the transport, but only if no marker was committed.
        Err(_) if guard.marker() == Marker::NotDispatched => Settled::PreDispatchFailure,
        Err(_) => Settled::OutcomeUnknown,
    }
}

/// `retry_allowed` is whether the guard allowed any `Retry` of this attempt.
fn classify(error: &HttpError, marker: Marker, retry_allowed: bool) -> Settled {
    if marker == Marker::NotDispatched {
        // The guard refused or failed before the first transmission.
        return Settled::PreDispatchFailure;
    }
    match error {
        // The resend follows an explicit `M_UNKNOWN_TOKEN` rejection, which
        // this error replaced: the homeserver did not act on the rejected
        // transmission. That proves nothing was stored only if it was the
        // only transmission. The SDK runs its retries before it handles the
        // rejection, so after an allowed `Retry` an earlier transmission of
        // unknown outcome may have stored the event.
        HttpError::TransmitRefused {
            reason: TransmitReason::AuthResend,
            ..
        }
        | HttpError::RefreshToken(_) => {
            return match retry_allowed {
                false => Settled::Rejected,
                true => Settled::OutcomeUnknown,
            };
        }
        // The earlier transmission's outcome is unknown, so a refused retry is
        // too. So is a refused repeat of the first transmission.
        HttpError::TransmitRefused { .. } => return Settled::OutcomeUnknown,
        _ => {}
    }
    // Only a Matrix error (a JSON `errcode`) proves that the homeserver
    // itself refused the event. A reverse proxy's 4xx, such as a `408` or an
    // HTML page, can come after it forwarded the request, and a `408` is a
    // timeout whatever its body.
    match error.as_client_api_error() {
        Some(api_error)
            if api_error.status_code.is_client_error()
                && api_error.status_code != StatusCode::REQUEST_TIMEOUT
                && error.client_api_error_kind().is_some() =>
        {
            Settled::Rejected
        }
        // 5xx, non-Matrix 4xx, timeouts, resets: the event may exist.
        _ => Settled::OutcomeUnknown,
    }
}

fn no_retry() -> RequestConfig {
    RequestConfig::new()
        .disable_retry()
        .timeout(Duration::from_secs(2))
}

/// Preparation, including the encryption steps, completes before the guard,
/// and the guard sees exactly the serialized room-event `PUT`.
#[tokio::test]
async fn guard_runs_after_encrypted_preparation_and_before_the_event_put() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(true))],
    )
    .await;
    let guard = DispatchGuard::new(&homeserver);
    let txn = TransactionId::new();

    let settled = dispatch(&room(&client), &guard, true, &txn, no_retry()).await;

    assert!(matches!(settled, Settled::Sent(_)), "{settled:?}");
    let log = homeserver.log();
    let members = log
        .iter()
        .position(|line| line.starts_with("GET ") && line.contains("/members"))
        .unwrap();
    let keys = log
        .iter()
        .rposition(|line| line.starts_with("POST /_matrix/client/v3/keys/query"))
        .unwrap();
    let guarded = homeserver.position("GUARD").unwrap();
    let put = homeserver
        .position("PUT /_matrix/client/v3/rooms/")
        .unwrap();
    assert!(log[members].contains("/members"), "{log:#?}");
    assert!(
        members < guarded && keys < guarded && guarded + 1 == put,
        "{log:#?}"
    );
    let expected_path = format!("/_matrix/client/v3/rooms/{ROOM}/send/m.room.encrypted/{txn}");
    assert_eq!(
        log[guarded],
        format!("GUARD Initial PUT {expected_path} -> allow"),
        "the guard sees the serialized request"
    );
    assert_eq!(homeserver.event_puts().len(), 1);
    assert_eq!(log.iter().filter(|l| l.starts_with("GUARD")).count(), 1);
}

/// A failed marker write keeps the event request away from the transport.
#[tokio::test]
async fn failed_marker_write_prevents_transmission() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(true))],
    )
    .await;
    let guard = DispatchGuard::new(&homeserver);
    guard.fail_marker_write.store(true, Ordering::SeqCst);

    let settled = dispatch(
        &room(&client),
        &guard,
        true,
        &TransactionId::new(),
        no_retry(),
    )
    .await;

    assert_eq!(settled, Settled::PreDispatchFailure);
    assert!(
        homeserver.event_puts().is_empty(),
        "{:#?}",
        homeserver.log()
    );
    assert!(homeserver.stored.lock().unwrap().is_empty());
}

/// A preparation failure (here, the member sync of an encrypted room) never
/// reaches the guard or the event endpoint.
#[tokio::test]
async fn preparation_failure_is_definitely_pre_dispatch() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(true))],
    )
    .await;
    homeserver.fail_members.store(true, Ordering::SeqCst);
    let guard = DispatchGuard::new(&homeserver);

    let settled = dispatch(
        &room(&client),
        &guard,
        true,
        &TransactionId::new(),
        no_retry(),
    )
    .await;

    assert_eq!(settled, Settled::PreDispatchFailure);
    assert_eq!(guard.marker(), Marker::NotDispatched);
    assert!(
        homeserver.position("GUARD").is_none(),
        "{:#?}",
        homeserver.log()
    );
    assert!(homeserver.event_puts().is_empty());
}

/// Media uploaded in plaintext, then the room gains encryption before the
/// event is prepared: preparation reports the encrypted decision, so the
/// worker re-uploads before any marker is written.
#[tokio::test]
async fn room_encrypted_during_upload_is_caught_before_the_marker() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![
            joined_room_sync("s1", initial_state(false)),
            joined_room_sync("s2", vec![encryption_event()]),
        ],
    )
    .await;
    let room = room(&client);
    // The worker's first reading picks a plaintext upload.
    let media_encrypted = room.latest_encryption_state().await.unwrap().is_encrypted();
    assert!(!media_encrypted);
    // Encryption arrives by sync while the upload runs.
    client
        .sync_once(SyncSettings::default().timeout(Duration::ZERO))
        .await
        .unwrap();
    let guard = DispatchGuard::new(&homeserver);
    let txn = TransactionId::new();

    let settled = dispatch(&room, &guard, media_encrypted, &txn, no_retry()).await;

    assert_eq!(
        settled,
        Settled::EncryptionMismatch {
            event_encrypted: true
        }
    );
    assert_eq!(guard.marker(), Marker::NotDispatched);
    assert!(homeserver.event_puts().is_empty());

    // After re-uploading as ciphertext, the same attempt proceeds.
    let settled = dispatch(&room, &guard, true, &txn, no_retry()).await;
    assert!(matches!(settled, Settled::Sent(_)), "{settled:?}");
    assert_eq!(homeserver.event_puts().len(), 1);
}

/// Both the upload and the SDK's cache say plaintext, but the homeserver holds
/// an encryption event sync has not delivered (a newly created encrypted
/// room). `prepare()` alone agrees with the stale upload and would commit the
/// marker for a plaintext event; the fresh lookup catches it first.
#[tokio::test]
async fn stale_plaintext_cache_is_caught_by_the_fresh_lookup() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    let room = room(&client);
    let media_encrypted = room.latest_encryption_state().await.unwrap().is_encrypted();
    assert!(!media_encrypted);
    *homeserver.encryption_state.lock().unwrap() =
        Some(json!({ "algorithm": "m.megolm.v1.aes-sha2" }));
    // The hazard: preparation reuses the cached `NotEncrypted` and reports
    // plaintext, which equals the stale upload reading.
    let stale = room
        .send_raw("m.room.message", media_content())
        .prepare()
        .await
        .unwrap();
    assert!(!stale.is_encrypted(), "the cache is stale");
    drop(stale);
    let guard = DispatchGuard::new(&homeserver);
    let txn = TransactionId::new();

    let settled = dispatch(&room, &guard, media_encrypted, &txn, no_retry()).await;

    assert_eq!(
        settled,
        Settled::EncryptionMismatch {
            event_encrypted: true
        }
    );
    assert_eq!(guard.marker(), Marker::NotDispatched);
    assert!(homeserver.event_puts().is_empty());

    // After re-uploading as ciphertext, the same attempt proceeds.
    let settled = dispatch(&room, &guard, true, &txn, no_retry()).await;
    assert!(matches!(settled, Settled::Sent(_)), "{settled:?}");
    assert!(homeserver
        .position("PUT /_matrix/client/v3/rooms/")
        .is_some());
    assert!(
        homeserver.event_puts()[0].contains("m.room.encrypted"),
        "{:#?}",
        homeserver.log()
    );
}

/// A failed fresh lookup is a pre-dispatch failure, not a plaintext send.
#[tokio::test]
async fn failed_fresh_lookup_is_pre_dispatch() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    let room = room(&client);
    *homeserver.encryption_state.lock().unwrap() = Some(json!("not an object"));
    let guard = DispatchGuard::new(&homeserver);

    let settled = dispatch(&room, &guard, false, &TransactionId::new(), no_retry()).await;

    assert_eq!(settled, Settled::PreDispatchFailure);
    assert!(homeserver.position("GUARD").is_none());
    assert!(homeserver.event_puts().is_empty());
}

/// Preparation reporting plaintext for a room known to be encrypted fails
/// before dispatch whatever the source of the knowledge (ADR 0143 § 4); an
/// upload that disagrees with a plaintext room is refused too.
#[test]
fn encryption_check_never_downgrades() {
    // (media, known, prepared)
    assert_eq!(check_encryption(true, true, true), Ok(()));
    assert_eq!(check_encryption(false, false, false), Ok(()));
    // The upload was ciphertext and preparation says plaintext: downgrade.
    assert_eq!(
        check_encryption(true, true, false),
        Err(Settled::EncryptionDowngrade)
    );
    // Only the fresh lookup knows the room is encrypted: still a downgrade.
    assert_eq!(
        check_encryption(false, true, false),
        Err(Settled::EncryptionDowngrade)
    );
    // The room became encrypted under a plaintext upload: re-upload.
    assert_eq!(
        check_encryption(false, true, true),
        Err(Settled::EncryptionMismatch {
            event_encrypted: true
        })
    );
    // A ciphertext upload is evidence on its own.
    assert_eq!(
        check_encryption(true, false, false),
        Err(Settled::EncryptionDowngrade)
    );
    // Preparation says encrypted for ciphertext media with no other evidence:
    // fine.
    assert_eq!(check_encryption(true, false, true), Ok(()));
}

/// The event is stored but the response never arrives: one `PUT`, and the
/// outcome is unknown.
#[tokio::test]
async fn lost_response_is_unknown_after_exactly_one_put() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::StoreThenStall);
    let guard = DispatchGuard::new(&homeserver);
    let config = RequestConfig::new()
        .disable_retry()
        .timeout(Duration::from_millis(300));

    let settled = dispatch(&room(&client), &guard, false, &TransactionId::new(), config).await;

    assert_eq!(settled, Settled::OutcomeUnknown);
    assert_eq!(homeserver.event_puts().len(), 1);
    assert_eq!(homeserver.stored.lock().unwrap().len(), 1);
}

/// With the SDK's own retries left on, an ambiguous `502` still produces one
/// `PUT`: the guard refuses the retry.
#[tokio::test]
async fn sdk_retry_after_an_ambiguous_error_is_refused() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::BadGateway);
    let guard = DispatchGuard::new(&homeserver);
    let retrying = RequestConfig::new()
        .retry_limit(3)
        .timeout(Duration::from_secs(2));

    let settled = dispatch(
        &room(&client),
        &guard,
        false,
        &TransactionId::new(),
        retrying,
    )
    .await;

    assert_eq!(settled, Settled::OutcomeUnknown);
    assert_eq!(homeserver.event_puts().len(), 1, "{:#?}", homeserver.log());
    let guarded: Vec<_> = homeserver
        .log()
        .into_iter()
        .filter(|line| line.starts_with("GUARD"))
        .collect();
    assert_eq!(guarded.len(), 2, "{guarded:#?}");
    assert!(guarded[1].starts_with("GUARD Retry") && guarded[1].ends_with("refuse"));
}

/// The same with retries disabled, as the worker will configure it: the
/// guard is consulted once.
#[tokio::test]
async fn ambiguous_error_without_retries_consults_the_guard_once() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::BadGateway);
    let guard = DispatchGuard::new(&homeserver);

    let settled = dispatch(
        &room(&client),
        &guard,
        false,
        &TransactionId::new(),
        no_retry(),
    )
    .await;

    assert_eq!(settled, Settled::OutcomeUnknown);
    assert_eq!(homeserver.event_puts().len(), 1);
    assert_eq!(
        homeserver
            .log()
            .iter()
            .filter(|l| l.starts_with("GUARD"))
            .count(),
        1
    );
}

#[tokio::test]
async fn unknown_token_resends_once_with_the_same_transaction_id() {
    check_auth_resend(false).await;
}

/// A newer token is already available when the first PUT is rejected.
/// The SDK must consult the guard even though it skips its own refresh.
#[tokio::test]
async fn unknown_token_with_a_newer_token_still_guards_the_resend() {
    check_auth_resend(true).await;
}

async fn check_auth_resend(refresh_in_flight: bool) {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    if refresh_in_flight {
        *homeserver.refresh_before_rejection.lock().unwrap() = Some(client.clone());
    }
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::UnknownToken);
    let guard = DispatchGuard::new(&homeserver);
    let txn = TransactionId::new();

    let settled = dispatch(&room(&client), &guard, false, &txn, no_retry()).await;

    assert_eq!(
        settled,
        Settled::Sent(format!("$ev-{txn}").try_into().unwrap())
    );
    let puts = homeserver.event_puts();
    assert_eq!(puts.len(), 2, "{:#?}", homeserver.log());
    assert!(puts.iter().all(|put| put.contains(txn.as_str())));
    assert!(puts[0].ends_with("token=token-1") && puts[1].ends_with("token=token-2"));
    let log = homeserver.log();
    let mut refreshes = log
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("POST /_matrix/client/v3/refresh"));
    let (refresh, _) = refreshes.next().unwrap();
    assert!(refreshes.next().is_none(), "{log:#?}");
    let resend = log
        .iter()
        .position(|line| line.starts_with("GUARD AuthResend"))
        .unwrap();
    assert!(refresh < resend, "{log:#?}");
    assert_eq!(homeserver.stored.lock().unwrap().len(), 1);
}

/// A guard that refuses the auth resend (logout began after the homeserver
/// rejected the token) leaves the attempt explicitly rejected after a single
/// `PUT`, not unknown: the media are released for a retry.
#[tokio::test]
async fn refused_auth_resend_settles_as_rejected_after_one_put() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::UnknownToken);
    let guard = DispatchGuard::new(&homeserver);
    guard.logout_started.store(true, Ordering::SeqCst);

    let settled = dispatch(
        &room(&client),
        &guard,
        false,
        &TransactionId::new(),
        no_retry(),
    )
    .await;

    assert_eq!(settled, Settled::Rejected);
    assert_eq!(guard.marker(), Marker::Dispatched);
    assert_eq!(homeserver.event_puts().len(), 1, "{:#?}", homeserver.log());
    assert!(homeserver.stored.lock().unwrap().is_empty());
    let log = homeserver.log();
    assert!(
        log.iter()
            .any(|line| line.starts_with("GUARD AuthResend") && line.ends_with("refuse")),
        "{log:#?}"
    );
}

/// If the guard ever allowed a `Retry`, a refused resend after a later
/// `M_UNKNOWN_TOKEN` is unknown, not rejected: the retried transmission's
/// predecessor may have stored the event. ADR 0143's guard never allows a
/// `Retry`; this pins what `classify` does if that policy is relaxed.
#[tokio::test]
async fn refused_auth_resend_after_an_allowed_retry_is_unknown() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .extend([PutReply::BadGateway, PutReply::UnknownToken]);
    let guard = DispatchGuard::new(&homeserver);
    guard.allow_retries.store(true, Ordering::SeqCst);
    guard.logout_started.store(true, Ordering::SeqCst);
    let retrying = RequestConfig::new()
        .retry_limit(3)
        .timeout(Duration::from_secs(2));

    let settled = dispatch(
        &room(&client),
        &guard,
        false,
        &TransactionId::new(),
        retrying,
    )
    .await;

    assert_eq!(settled, Settled::OutcomeUnknown, "{:#?}", homeserver.log());
    assert!(guard.retry_allowed());
    assert_eq!(homeserver.event_puts().len(), 2, "{:#?}", homeserver.log());
    let guarded: Vec<_> = homeserver
        .log()
        .into_iter()
        .filter(|line| line.starts_with("GUARD"))
        .collect();
    assert_eq!(guarded.len(), 3, "{guarded:#?}");
    assert!(guarded[1].starts_with("GUARD Retry") && guarded[1].ends_with("allow"));
    assert!(guarded[2].starts_with("GUARD AuthResend") && guarded[2].ends_with("refuse"));
}

/// An explicit refusal of the event settles as a definite failure.
#[tokio::test]
async fn explicit_rejection_settles_as_rejected() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::Forbidden);
    let guard = DispatchGuard::new(&homeserver);

    let settled = dispatch(
        &room(&client),
        &guard,
        false,
        &TransactionId::new(),
        no_retry(),
    )
    .await;

    assert_eq!(settled, Settled::Rejected);
    assert_eq!(homeserver.event_puts().len(), 1);
}

/// A 4xx that is not a Matrix error, or any `408`, does not prove the
/// homeserver refused the event, so it settles as unknown, not as a definite
/// failure.
#[tokio::test]
async fn proxy_client_error_after_forwarding_is_unknown() {
    for (status, errcode) in [
        (StatusCode::REQUEST_TIMEOUT, None),
        (StatusCode::BAD_REQUEST, None),
        (StatusCode::REQUEST_TIMEOUT, Some("M_UNKNOWN")),
    ] {
        let homeserver = Arc::new(Homeserver::default());
        let client = synced_client(
            &homeserver,
            vec![joined_room_sync("s1", initial_state(false))],
        )
        .await;
        homeserver
            .puts
            .lock()
            .unwrap()
            .push_back(PutReply::StoreThenClientError(status, errcode));
        let guard = DispatchGuard::new(&homeserver);

        let settled = dispatch(
            &room(&client),
            &guard,
            false,
            &TransactionId::new(),
            no_retry(),
        )
        .await;

        assert_eq!(settled, Settled::OutcomeUnknown, "{status} {errcode:?}");
        assert_eq!(homeserver.stored.lock().unwrap().len(), 1);
    }
}

/// A second dispatch of an attempt whose marker is committed never reaches
/// the transport, whatever the first outcome was.
#[tokio::test]
async fn committed_marker_blocks_a_second_initial_dispatch() {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(false))],
    )
    .await;
    homeserver
        .puts
        .lock()
        .unwrap()
        .push_back(PutReply::BadGateway);
    let guard = DispatchGuard::new(&homeserver);
    let txn = TransactionId::new();

    assert_eq!(
        dispatch(&room(&client), &guard, false, &txn, no_retry()).await,
        Settled::OutcomeUnknown
    );
    assert_eq!(
        dispatch(&room(&client), &guard, false, &txn, no_retry()).await,
        Settled::OutcomeUnknown,
        "a replayed dispatch is refused by the marker"
    );
    assert_eq!(homeserver.event_puts().len(), 1);
}
