//! Handler and worker tests for asynchronous `send-media` (ADR 0143 sections
//! 1, 2 and 5; issues 1463 and 1464).
//!
//! They need Postgres and are `#[ignore]`d by default. The worker's queue
//! adopts every account's queued sends, so run them one at a time on a fresh
//! database:
//!
//! ```sh
//! DATABASE_URL=postgres:///axon_test?host=/var/run/postgresql \
//!   cargo test -p axon-api --test media_send_async -- --ignored --test-threads=1
//! ```

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axon_api::{
    AppState, ClaimedFile, ClaimedUpload, Formatted, MediaSendPorts, MediaSends, MessageSender,
    Relation, SendError, SendThumbnail, StageUploadError, StageUploadRequest, StagedUpload,
    StagedUploadService, SyncStateProvider, UploadStream,
};
use axon_core::media_attempt::{
    failure_codes, matrix_transaction_id, LedgerError, MediaAttempt, MediaAttemptFailure,
    MediaAttemptOutcome, MediaSendLedger,
};
use axon_core::LiveFrame;
use axon_store::{
    AccountState, MediaSendMarker, MediaUploadKind, MediaUploadState, NewEvent, NewMediaUpload,
    Store,
};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Utc;
use common::{
    StubDeviceList, StubLifecycle, StubMediaProxy, StubTokenVerifier, StubTrust, StubVerification,
    TEST_TOKEN,
};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

const ROOM: &str = "!room:localhost";

async fn store() -> Store {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
    Store::connect(&url, 5).await.expect("connect + migrate")
}

/// The prefix of this binary's accounts' user ids.
const USER_PREFIX: &str = "@async-send-test-";

/// An active, signed-in account.
async fn account(store: &Store) -> Uuid {
    let user = format!("{USER_PREFIX}{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    store
        .set_account_matrix_session(account_id, "DEVICE", "token", "key")
        .await
        .expect("session");
    account_id
}

async fn staged(store: &Store, account_id: Uuid, kind: MediaUploadKind) -> Uuid {
    let upload_id = Uuid::new_v4();
    store
        .insert_media_upload(&NewMediaUpload {
            upload_id,
            account_id,
            kind,
            filename: "photo.png",
            content_type: Some("image/png"),
            size_bytes: 3,
            path: "/staging/photo",
            expires_at: Utc::now() + chrono::Duration::hours(24),
        })
        .await
        .expect("stage");
    upload_id
}

async fn upload_state(
    store: &Store,
    account_id: Uuid,
    upload_id: Uuid,
) -> Option<MediaUploadState> {
    store
        .get_media_upload(account_id, upload_id)
        .await
        .expect("upload")
        .map(|row| row.state)
}

/// How a scripted attempt ends.
#[derive(Clone)]
enum Script {
    /// Upload, mark, and succeed.
    Sent,
    /// Fail before the event request.
    Fail(MediaAttemptFailure),
    /// Upload, mark, then lose the response.
    Unknown,
    /// Panic before the marker.
    Panic,
    /// Upload, then wait for `release` before the marker and success.
    Hold(Arc<tokio::sync::Notify>),
    /// Upload and mark, then wait for `release` and lose the response.
    UnknownAfter(Arc<tokio::sync::Notify>),
    /// Upload and mark, then report a rejection of the event request.
    RejectedAfterMarker(MediaAttemptFailure),
    /// Upload, wait for `release`, then try the marker. A refusal is
    /// recorded, and the attempt fails as the dispatch guard fails it.
    MarkAfter(Arc<tokio::sync::Notify>, Arc<Mutex<Option<LedgerError>>>),
}

/// One attempt as the sender saw it.
#[derive(Clone, Debug)]
struct Seen {
    send_id: Uuid,
    attempt: i32,
    device_id: String,
    caption: String,
    previews: Option<usize>,
    thumbnail: bool,
}

#[derive(Default)]
struct AttemptSender {
    script: Mutex<VecDeque<Script>>,
    seen: Mutex<Vec<Seen>>,
}

impl AttemptSender {
    fn with(script: impl IntoIterator<Item = Script>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into_iter().collect()),
            seen: Mutex::default(),
        })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl MessageSender for AttemptSender {
    async fn send_message(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
        _: Option<Formatted<'_>>,
        _: Relation<'_>,
        _matrix_txn: Option<&str>,
    ) -> Result<String, SendError> {
        unreachable!()
    }
    async fn send_media(
        &self,
        _: Uuid,
        _: &str,
        _: axon_core::MediaSend,
        _: Option<&str>,
        _: Option<Formatted<'_>>,
        _: Relation<'_>,
        _: Option<&str>,
    ) -> Result<String, SendError> {
        unreachable!()
    }
    async fn send_media_attempt(
        &self,
        _account_id: Uuid,
        _room_id: &str,
        attempt: MediaAttempt<'_>,
        ledger: Arc<dyn MediaSendLedger>,
    ) -> MediaAttemptOutcome {
        self.seen.lock().unwrap().push(Seen {
            send_id: attempt.send_id,
            attempt: attempt.attempt,
            device_id: attempt.device_id.to_owned(),
            caption: attempt.caption.to_owned(),
            previews: attempt.previews.as_ref().map(Vec::len),
            thumbnail: attempt.media.attachment.thumbnail.is_some(),
        });
        let script = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Script::Sent);
        let event_id = format!("$sent-{}-{}", attempt.send_id, attempt.attempt);
        match script {
            Script::Fail(failure) => MediaAttemptOutcome::Failed(failure),
            Script::RejectedAfterMarker(failure) => {
                ledger.uploaded().await.expect("uploaded");
                ledger.mark_dispatched().await.expect("marked");
                MediaAttemptOutcome::Failed(failure)
            }
            Script::Panic => panic!("a scripted panic"),
            Script::MarkAfter(release, refused) => {
                ledger.uploaded().await.expect("uploaded");
                release.notified().await;
                match ledger.mark_dispatched().await {
                    Ok(()) => MediaAttemptOutcome::Sent { event_id },
                    Err(error) => {
                        *refused.lock().unwrap() = Some(error);
                        MediaAttemptOutcome::Failed(MediaAttemptFailure::retryable(
                            failure_codes::ACCOUNT_UNAVAILABLE,
                        ))
                    }
                }
            }
            Script::Sent | Script::Unknown | Script::Hold(_) | Script::UnknownAfter(_) => {
                ledger.uploaded().await.expect("uploaded");
                if let Script::Hold(release) = &script {
                    release.notified().await;
                }
                ledger.mark_dispatched().await.expect("marked");
                if let Script::UnknownAfter(release) = &script {
                    release.notified().await;
                }
                match script {
                    Script::Unknown | Script::UnknownAfter(_) => {
                        MediaAttemptOutcome::OutcomeUnknown
                    }
                    _ => MediaAttemptOutcome::Sent { event_id },
                }
            }
        }
    }
    async fn edit(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
        _: axon_core::edit_preview::PreviewEdit<'_>,
    ) -> Result<String, SendError> {
        unreachable!()
    }
    async fn redact(
        &self,
        _: Uuid,
        _: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<String, SendError> {
        unreachable!()
    }
    async fn react(&self, _: Uuid, _: &str, _: &str, _: &str) -> Result<String, SendError> {
        unreachable!()
    }
}

/// What the staging service says about each claimed upload.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Ok,
    Invalid,
    /// Wait on the service's gate first.
    Gated,
}

struct ClaimedUploads {
    original: Mutex<Check>,
    thumbnail: Mutex<Check>,
    gate: tokio::sync::Notify,
    removed: Mutex<Vec<Uuid>>,
}

impl ClaimedUploads {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            original: Mutex::new(Check::Ok),
            thumbnail: Mutex::new(Check::Ok),
            gate: tokio::sync::Notify::new(),
            removed: Mutex::default(),
        })
    }
}

#[async_trait]
impl StagedUploadService for ClaimedUploads {
    async fn stage_upload(
        &self,
        _: StageUploadRequest,
        _: UploadStream,
    ) -> Result<StagedUpload, StageUploadError> {
        unreachable!()
    }
    async fn delete_upload(&self, _: Uuid, _: Uuid) -> Result<(), StageUploadError> {
        unreachable!()
    }
    async fn claim_upload(&self, _: Uuid, _: Uuid) -> Result<ClaimedUpload, StageUploadError> {
        unreachable!()
    }
    async fn complete_upload(&self, _: Uuid, _: Uuid) -> Result<(), StageUploadError> {
        unreachable!()
    }
    async fn release_upload(&self, _: Uuid, _: Uuid) -> Result<(), StageUploadError> {
        unreachable!()
    }
    async fn check_claimed_file(
        &self,
        row: &axon_store::MediaUpload,
    ) -> Result<ClaimedFile, StageUploadError> {
        let check = *self.original.lock().unwrap();
        if check == Check::Gated {
            self.gate.notified().await;
        }
        if check == Check::Invalid {
            return Err(StageUploadError::NotFound("upload file not found".into()));
        }
        Ok(ClaimedFile {
            upload_id: row.upload_id,
            kind: row.kind.into(),
            filename: row.filename.clone(),
            content_type: row.content_type.clone(),
            size_bytes: 3,
            body: axon_api::ClaimedBody::Bytes(b"abc".to_vec()),
        })
    }
    async fn check_claimed_thumbnail(
        &self,
        _row: &axon_store::MediaUpload,
        _budget: Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        match *self.thumbnail.lock().unwrap() {
            Check::Invalid => Err(StageUploadError::Invalid("not an image".into())),
            _ => Ok(SendThumbnail::Ready(axon_core::MediaThumbnail {
                bytes: b"jpeg".to_vec(),
                mimetype: "image/jpeg".into(),
                width: 8,
                height: 6,
            })),
        }
    }
    async fn check_claimed_preview(
        &self,
        _row: &axon_store::MediaUpload,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        Err(StageUploadError::Invalid("no previews here".into()))
    }
    async fn remove_consumed_files(&self, rows: &[axon_store::MediaUpload]) {
        self.removed
            .lock()
            .unwrap()
            .extend(rows.iter().map(|r| r.upload_id));
    }
}

/// `ready` for the accounts it lists, `connecting` for every other.
#[derive(Default)]
struct Ready(Mutex<Vec<Uuid>>);

impl SyncStateProvider for Ready {
    fn sync_state(&self, account_id: Uuid) -> &'static str {
        if self.0.lock().unwrap().contains(&account_id) {
            "ready"
        } else {
            "connecting"
        }
    }
}

struct Harness {
    store: Store,
    app: axum::Router,
    sends: Arc<MediaSends>,
    sender: Arc<AttemptSender>,
    uploads: Arc<ClaimedUploads>,
    ready: Arc<Ready>,
    live: broadcast::Receiver<LiveFrame>,
    account_id: Uuid,
}

async fn harness(script: impl IntoIterator<Item = Script>) -> Harness {
    let store = store().await;
    let account_id = account(&store).await;
    harness_for(store, account_id, script, true).await
}

/// Delete the accounts, and with them the sends, of earlier runs that
/// failed before cleaning up: the queue adopts every account's queued sends,
/// and leftovers would hold admission slots.
async fn remove_leftovers(store: &Store, keep: Uuid) {
    for account in store.list_accounts().await.expect("accounts") {
        if account.user_id.starts_with(USER_PREFIX) && account.account_id != keep {
            store
                .delete_account_row(account.account_id)
                .await
                .expect("delete leftover");
        }
    }
}

async fn harness_for(
    store: Store,
    account_id: Uuid,
    script: impl IntoIterator<Item = Script>,
    ready: bool,
) -> Harness {
    remove_leftovers(&store, account_id).await;
    let (live_tx, live) = broadcast::channel(256);
    let sender = AttemptSender::with(script);
    let uploads = ClaimedUploads::ok();
    let ready_accounts = Arc::new(Ready::default());
    if ready {
        ready_accounts.0.lock().unwrap().push(account_id);
    }
    let recovered = axon_api::recover_media_sends(&store, &*uploads)
        .await
        .expect("recover");
    let sends = MediaSends::start(
        recovered,
        MediaSendPorts {
            store: store.clone(),
            sender: sender.clone(),
            uploads: uploads.clone(),
            thumbnailer: None,
            live: live_tx.clone(),
            sync_state: ready_accounts.clone(),
        },
        2,
    )
    .await
    .expect("start");
    let app = axon_api::router(
        AppState::new(
            store.clone(),
            live_tx,
            sender.clone(),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_staged_uploads(uploads.clone())
        .with_media_sends(sends.clone()),
    );
    Harness {
        store,
        app,
        sends,
        sender,
        uploads,
        ready: ready_accounts,
        live,
        account_id,
    }
}

impl Harness {
    async fn request(&self, method: &str, uri: &str, body: Option<Value>) -> Response {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {TEST_TOKEN}"))
            .header("content-type", "application/json");
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let resp = self
            .app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .expect("request");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        Response {
            status,
            headers,
            json,
        }
    }

    async fn post(&self, body: Value) -> Response {
        let uri = format!(
            "/v1/accounts/{}/rooms/{ROOM}/send-media/async",
            self.account_id
        );
        self.request("POST", &uri, Some(body)).await
    }

    async fn get(&self, send_id: &str) -> Response {
        let uri = format!(
            "/v1/accounts/{}/rooms/{ROOM}/send-media/async/{send_id}",
            self.account_id
        );
        self.request("GET", &uri, None).await
    }

    async fn staged(&self, kind: MediaUploadKind) -> Uuid {
        staged(&self.store, self.account_id, kind).await
    }

    async fn upload_state(&self, upload_id: Uuid) -> Option<MediaUploadState> {
        upload_state(&self.store, self.account_id, upload_id).await
    }

    /// Poll the status until it reaches `state`.
    async fn until(&self, send_id: &str, state: &str) -> Value {
        for _ in 0..200 {
            let status = self.get(send_id).await;
            if status.json["data"]["state"] == state {
                return status.json["data"].clone();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("send {send_id} never reached {state}");
    }

    /// Every `media_send.updated` state seen so far for `send_id`.
    fn states(&mut self, send_id: &str) -> Vec<(i64, String)> {
        let mut states = Vec::new();
        while let Ok(frame) = self.live.try_recv() {
            if let LiveFrame::MediaSendUpdated(status) = frame {
                if status.send_id.to_string() == send_id {
                    states.push((status.revision, status.state.as_str().to_owned()));
                }
            }
        }
        states
    }

    async fn cleanup(self) {
        self.store
            .delete_account_row(self.account_id)
            .await
            .expect("delete account");
    }
}

struct Response {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    json: Value,
}

fn body(upload_id: Uuid, txn_id: &str) -> Value {
    json!({ "upload_id": upload_id, "caption": "hello", "txn_id": txn_id })
}

/// ADR 0143 sections 1 to 3: `202` with a `Location`, then the worker sends
/// it under the identity that accepted it, every change goes out on the
/// socket in revision order, the status ends `sent`, and the uploads are
/// consumed. A repeat with fresh uploads is a lookup that sends nothing and
/// leaves its own uploads alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_accepted_send_runs_and_a_repeat_returns_its_status() {
    let mut h = harness([Script::Sent]).await;
    let original = h.staged(MediaUploadKind::Image).await;
    let thumbnail = h.staged(MediaUploadKind::Image).await;
    let mut request = body(original, "t-sent");
    request["thumbnail_upload_id"] = json!(thumbnail);
    request["info"] = json!({"width": 4, "height": 3});

    let accepted = h.post(request.clone()).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.json);
    let data = &accepted.json["data"];
    let send_id = data["send_id"].as_str().unwrap().to_owned();
    assert_eq!(data["state"], "queued");
    assert_eq!(data["attempt"], 1);
    assert_eq!(data["txn_id"], "t-sent");
    assert_eq!(
        accepted.headers["location"],
        format!(
            "/v1/accounts/{}/rooms/{ROOM}/send-media/async/{send_id}",
            h.account_id
        )
    );

    let sent = h.until(&send_id, "sent").await;
    assert_eq!(sent["event_id"], format!("$sent-{send_id}-1"));
    let got = h.get(&send_id).await;
    assert_eq!(got.headers["cache-control"], "no-store");
    let seen = h.sender.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].device_id, "DEVICE");
    assert_eq!(seen[0].caption, "hello");
    assert!(seen[0].thumbnail, "the normalised client thumbnail is sent");
    assert_eq!(seen[0].previews, None);
    for id in [original, thumbnail] {
        assert_eq!(h.upload_state(id).await, None, "consumed");
    }
    let mut removed = h.uploads.removed.lock().unwrap().clone();
    removed.sort();
    let mut expected = vec![original, thumbnail];
    expected.sort();
    assert_eq!(removed, expected, "their files are removed");

    let states = h.states(&send_id);
    let names: Vec<_> = states.iter().map(|(_, s)| s.as_str()).collect();
    assert_eq!(names, ["queued", "uploading", "sending", "sent"]);
    assert!(states.windows(2).all(|w| w[0].0 < w[1].0), "{states:?}");

    // A lost 202: the client repeats its request with replacement uploads.
    let fresh = h.staged(MediaUploadKind::Image).await;
    let fresh_thumbnail = h.staged(MediaUploadKind::Image).await;
    request["upload_id"] = json!(fresh);
    request["thumbnail_upload_id"] = json!(fresh_thumbnail);
    let replay = h.post(request).await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.json);
    assert_eq!(replay.json["data"]["send_id"], send_id);
    assert_eq!(replay.json["data"]["state"], "sent");
    assert_eq!(h.sender.seen().len(), 1, "nothing sent again");
    assert_eq!(
        h.upload_state(fresh).await,
        Some(MediaUploadState::Staged),
        "a lookup claims nothing"
    );
    h.cleanup().await;
}

/// ADR 0143 section 1: what `send-media` refuses before claiming is refused
/// here too, and the async route needs a `txn_id`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn preflight_refuses_before_claiming() {
    let h = harness([]).await;
    let upload = h.staged(MediaUploadKind::Image).await;
    for (what, request) in [
        ("no txn_id", json!({ "upload_id": upload })),
        (
            "unpaired info",
            json!({ "upload_id": upload, "txn_id": "t", "info": {"width": 4} }),
        ),
        (
            "formatting without a caption",
            json!({ "upload_id": upload, "txn_id": "t", "format": "org.matrix.custom.html", "formatted_body": "<b>x</b>" }),
        ),
        (
            "retry_of zero",
            json!({ "upload_id": upload, "txn_id": "t", "retry_of": 0 }),
        ),
        (
            "the thumbnail is the original",
            json!({ "upload_id": upload, "txn_id": "t", "thumbnail_upload_id": upload }),
        ),
        (
            "a malformed reply_to",
            json!({ "upload_id": upload, "txn_id": "t", "reply_to": "not-an-event" }),
        ),
        (
            "a malformed thread_root, with previews",
            json!({ "upload_id": upload, "txn_id": "t", "thread_root": "$a:bad host", "url_previews": [] }),
        ),
        (
            "a caption the job cannot store",
            json!({ "upload_id": upload, "txn_id": "t", "caption": "a\u{0}b" }),
        ),
    ] {
        let response = h.post(request).await;
        assert_eq!(
            response.status,
            StatusCode::BAD_REQUEST,
            "{what}: {}",
            response.json
        );
    }
    // A field the upload's kind cannot carry is found once it is claimed,
    // and releases the claim.
    let audio = h.staged(MediaUploadKind::Audio).await;
    let response = h
        .post(json!({ "upload_id": audio, "txn_id": "t-kind", "info": {"width": 4, "height": 3} }))
        .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.json
    );
    for id in [upload, audio] {
        assert_eq!(h.upload_state(id).await, Some(MediaUploadState::Staged));
    }
    h.cleanup().await;
}

/// ADR 0143 section 2: an invalid thumbnail is a `400` that releases every
/// claim, including the original's, and the transaction can be admitted
/// again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_validation_releases_every_claim_and_frees_the_transaction() {
    let h = harness([Script::Sent]).await;
    let original = h.staged(MediaUploadKind::Image).await;
    let thumbnail = h.staged(MediaUploadKind::Image).await;
    let mut request = body(original, "t-invalid");
    request["thumbnail_upload_id"] = json!(thumbnail);
    *h.uploads.thumbnail.lock().unwrap() = Check::Invalid;
    let refused = h.post(request.clone()).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.json);
    for id in [original, thumbnail] {
        assert_eq!(h.upload_state(id).await, Some(MediaUploadState::Staged));
    }
    *h.uploads.thumbnail.lock().unwrap() = Check::Ok;
    let accepted = h.post(request).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.json);
    assert_eq!(accepted.json["data"]["attempt"], 1);
    h.until(accepted.json["data"]["send_id"].as_str().unwrap(), "sent")
        .await;
    h.cleanup().await;
}

/// ADR 0143 section 2: a different body under the same `txn_id` is a `409`
/// that leaves the caller's uploads staged; an unknown upload is a `404`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn conflicts_and_missing_uploads_claim_nothing() {
    let h = harness([Script::Sent]).await;
    let first = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(first, "t-conflict")).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED);
    let other = h.staged(MediaUploadKind::Image).await;
    let mut different = body(other, "t-conflict");
    different["caption"] = json!("something else");
    let conflict = h.post(different).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.json);
    assert_eq!(h.upload_state(other).await, Some(MediaUploadState::Staged));
    let missing = h.post(body(Uuid::new_v4(), "t-missing")).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.json);
    let retry_of_nothing = {
        let mut request = body(other, "t-never");
        request["retry_of"] = json!(1);
        h.post(request).await
    };
    assert_eq!(retry_of_nothing.status, StatusCode::CONFLICT);
    assert_eq!(h.upload_state(other).await, Some(MediaUploadState::Staged));
    h.until(accepted.json["data"]["send_id"].as_str().unwrap(), "sent")
        .await;
    h.cleanup().await;
}

/// ADR 0143 sections 2 and 6: a retryable failure releases the uploads for
/// at most 15 minutes, and `retry_of` admits a second attempt with fresh
/// uploads. A stale selector is a `409`; replaying an accepted one is a
/// lookup.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retryable_failure_can_be_retried_with_retry_of() {
    let h = harness([
        Script::Fail(MediaAttemptFailure::retryable(
            failure_codes::UPSTREAM_ERROR,
        )),
        Script::Sent,
    ])
    .await;
    let first = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(first, "t-retry")).await;
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed = h.until(&send_id, "failed").await;
    assert_eq!(
        failed["error"],
        json!({"code": "upstream_error", "retry_allowed": true})
    );
    let row = h
        .store
        .get_media_upload(h.account_id, first)
        .await
        .unwrap()
        .expect("released, not consumed");
    assert_eq!(row.state, MediaUploadState::Staged);
    assert!(row.expires_at <= Utc::now() + chrono::Duration::minutes(15));

    let stale = {
        let mut request = body(first, "t-retry");
        request["retry_of"] = json!(5);
        h.post(request).await
    };
    assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.json);

    let replacement = h.staged(MediaUploadKind::Image).await;
    let mut retry = body(replacement, "t-retry");
    retry["retry_of"] = json!(1);
    let second = h.post(retry.clone()).await;
    assert_eq!(second.status, StatusCode::ACCEPTED, "{}", second.json);
    assert_eq!(second.json["data"]["send_id"], send_id);
    assert_eq!(second.json["data"]["attempt"], 2);
    let sent = h.until(&send_id, "sent").await;
    assert_eq!(sent["event_id"], format!("$sent-{send_id}-2"));
    // The released first upload is the client's again.
    assert_eq!(h.upload_state(first).await, Some(MediaUploadState::Staged));
    let replay = h.post(retry).await;
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(replay.json["data"]["attempt"], 2);
    let attempts: Vec<_> = h.sender.seen().iter().map(|s| s.attempt).collect();
    assert_eq!(attempts, [1, 2]);
    h.cleanup().await;
}

/// ADR 0143 section 2: an attempt whose outcome is unknown is never sent
/// again, even when `retry_of` names its attempt; neither is a send that
/// failed for good.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unknown_or_permanent_outcome_allocates_no_attempt() {
    let h = harness([
        Script::Unknown,
        Script::Fail(MediaAttemptFailure::permanent(failure_codes::FORBIDDEN)),
    ])
    .await;
    for (txn, state) in [("t-unknown", "outcome_unknown"), ("t-forbidden", "failed")] {
        let upload = h.staged(MediaUploadKind::Image).await;
        let accepted = h.post(body(upload, txn)).await;
        let send_id = accepted.json["data"]["send_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let settled = h.until(&send_id, state).await;
        if state == "outcome_unknown" {
            assert_eq!(settled["reconciliation_open"], true);
            assert_eq!(h.upload_state(upload).await, None, "consumed");
        } else {
            assert_eq!(settled["error"]["retry_allowed"], false);
        }
        let again = h.staged(MediaUploadKind::Image).await;
        let mut retry = body(again, txn);
        retry["retry_of"] = json!(1);
        let answer = h.post(retry).await;
        assert_eq!(answer.status, StatusCode::OK, "{txn}: {}", answer.json);
        assert_eq!(answer.json["data"]["attempt"], 1);
        assert_eq!(h.upload_state(again).await, Some(MediaUploadState::Staged));
    }
    assert_eq!(h.sender.seen().len(), 2, "each sent once");
    h.cleanup().await;
}

/// A panic in the attempt, before its marker, settles it as a retryable
/// internal failure instead of leaving it running until the next boot.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_panicking_attempt_still_settles() {
    let h = harness([Script::Panic]).await;
    let upload = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(upload, "t-panic")).await;
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed = h.until(&send_id, "failed").await;
    assert_eq!(
        failed["error"],
        json!({"code": "internal", "retry_allowed": true})
    );
    assert_eq!(h.upload_state(upload).await, Some(MediaUploadState::Staged));
    h.cleanup().await;
}

/// ADR 0143 section 5: with 16 sends admitted, queued or running, a new one
/// is a `503` with `Retry-After` before any upload is claimed, while a
/// repeat of an accepted one is still answered.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_full_admission_refuses_new_sends_but_answers_repeats() {
    let store = store().await;
    let account_id = account(&store).await;
    // Not ready: accepted sends stay queued.
    let h = harness_for(store, account_id, [], false).await;
    let mut first = None;
    for i in 0..axon_api::MAX_ACTIVE_SENDS {
        let upload = h.staged(MediaUploadKind::File).await;
        let request = json!({ "upload_id": upload, "txn_id": format!("t-full-{i}") });
        let accepted = h.post(request.clone()).await;
        assert_eq!(
            accepted.status,
            StatusCode::ACCEPTED,
            "{i}: {}",
            accepted.json
        );
        first.get_or_insert(request);
    }
    let upload = h.staged(MediaUploadKind::File).await;
    let refused = h
        .post(json!({ "upload_id": upload, "txn_id": "t-full-extra" }))
        .await;
    assert_eq!(
        refused.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        refused.json
    );
    assert!(refused.headers.contains_key("retry-after"));
    assert_eq!(h.upload_state(upload).await, Some(MediaUploadState::Staged));
    let repeat = h.post(first.unwrap()).await;
    assert_eq!(repeat.status, StatusCode::OK, "{}", repeat.json);

    // Once the account is ready, the queue drains and admission opens.
    h.ready.0.lock().unwrap().push(h.account_id);
    let mut admitted = false;
    for _ in 0..200 {
        let response = h
            .post(json!({ "upload_id": upload, "txn_id": "t-full-extra" }))
            .await;
        if response.status == StatusCode::ACCEPTED {
            admitted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(admitted, "admission reopened");
    // Every queued send, and the one admitted after them, runs.
    for _ in 0..400 {
        if h.sender.seen().len() > axon_api::MAX_ACTIVE_SENDS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(h.sender.seen().len(), axon_api::MAX_ACTIVE_SENDS + 1);
    h.cleanup().await;
}

async fn raw_pool() -> sqlx_postgres::PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    sqlx_postgres::PgPool::connect(&url).await.expect("connect")
}

async fn execute(pool: &sqlx_postgres::PgPool, sql: &str) {
    sqlx_core::raw_sql::raw_sql(sql)
        .execute(pool)
        .await
        .expect(sql);
}

/// ADR 0143 section 5: a worker that takes an attempt past its queue deadline
/// settles it there, rather than free its slot while the row is still queued
/// and leave it to the next maintenance pass (15 s, longer than this waits).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_attempt_taken_past_its_deadline_is_settled_by_the_worker() {
    let store = store().await;
    let account_id = account(&store).await;
    let h = harness_for(store, account_id, [], false).await;
    let upload = h.staged(MediaUploadKind::File).await;
    let accepted = h.post(body(upload, "t-late")).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.json);
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    execute(
        &raw_pool().await,
        &format!(
            "UPDATE media_sends SET queue_deadline = now() - interval '1 second' \
             WHERE send_id = '{send_id}'"
        ),
    )
    .await;

    h.ready.0.lock().unwrap().push(h.account_id);
    let failed = h.until(&send_id, "failed").await;
    assert_eq!(failed["error"]["code"], failure_codes::QUEUE_TIMEOUT);
    assert_eq!(failed["error"]["retry_allowed"], true);
    assert_eq!(h.upload_state(upload).await, Some(MediaUploadState::Staged));
    assert!(h.sender.seen().is_empty());
    h.cleanup().await;
}

/// ADR 0143 section 5: an attempt that could not be started is still queued,
/// so it keeps its slot and is tried again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_attempt_that_cannot_start_keeps_its_slot_and_is_tried_again() {
    let store = store().await;
    let account_id = account(&store).await;
    let h = harness_for(store, account_id, [], false).await;
    let mut send_ids = Vec::new();
    for i in 0..axon_api::MAX_ACTIVE_SENDS {
        let upload = h.staged(MediaUploadKind::File).await;
        let accepted = h.post(body(upload, &format!("t-start-{i}"))).await;
        assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.json);
        send_ids.push(
            accepted.json["data"]["send_id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let pool = raw_pool().await;
    let drop_trigger = "DROP TRIGGER IF EXISTS test_refuse_start ON media_sends; \
                        DROP FUNCTION IF EXISTS test_refuse_start()";
    execute(&pool, drop_trigger).await;
    execute(
        &pool,
        "CREATE FUNCTION test_refuse_start() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
         CREATE TRIGGER test_refuse_start BEFORE UPDATE ON media_sends \
         FOR EACH ROW WHEN (NEW.state = 'uploading') EXECUTE FUNCTION test_refuse_start()",
    )
    .await;

    h.ready.0.lock().unwrap().push(h.account_id);
    let extra = h.staged(MediaUploadKind::File).await;
    let mut while_refused = Vec::new();
    for _ in 0..20 {
        while_refused.push(h.post(body(extra, "t-start-extra")).await.status);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Dropped before any assertion, so a failure leaves no trigger behind.
    execute(&pool, drop_trigger).await;
    assert!(
        while_refused
            .iter()
            .all(|status| *status == StatusCode::SERVICE_UNAVAILABLE),
        "every slot is still held: {while_refused:?}"
    );
    for send_id in &send_ids {
        h.until(send_id, "sent").await;
    }
    h.cleanup().await;
}

/// An attempt whose outcome the store refuses keeps its slot and is tried
/// until it settles, with its event id, however long that takes. Its worker
/// moves on: two workers run every send here while none of them settles.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_outcome_the_store_refuses_is_settled_once_it_recovers() {
    let mut h = harness([]).await;
    let pool = raw_pool().await;
    let drop_trigger = "DROP TRIGGER IF EXISTS test_refuse_sent ON media_sends; \
                        DROP FUNCTION IF EXISTS test_refuse_sent()";
    execute(&pool, drop_trigger).await;
    execute(
        &pool,
        "CREATE FUNCTION test_refuse_sent() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
         CREATE TRIGGER test_refuse_sent BEFORE UPDATE ON media_sends \
         FOR EACH ROW WHEN (NEW.state = 'sent') EXECUTE FUNCTION test_refuse_sent()",
    )
    .await;

    let mut sends = Vec::new();
    for i in 0..axon_api::MAX_ACTIVE_SENDS {
        let upload = h.staged(MediaUploadKind::File).await;
        let accepted = h.post(body(upload, &format!("t-settle-{i}"))).await;
        let send_id = accepted.json["data"]["send_id"].as_str().map(str::to_owned);
        sends.push((accepted.status, send_id, upload));
    }
    for _ in 0..200 {
        if h.sender.seen().len() == sends.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let ran = h.sender.seen().len();
    // Longer than a bounded handful of quick tries would last.
    tokio::time::sleep(Duration::from_secs(12)).await;
    let extra = h.staged(MediaUploadKind::File).await;
    let while_refused = h.post(body(extra, "t-settle-extra")).await.status;
    // Dropped before any assertion, so a failure leaves no trigger behind.
    execute(&pool, drop_trigger).await;

    assert_eq!(ran, sends.len(), "unsettled sends do not hold the workers");
    assert_eq!(
        while_refused,
        StatusCode::SERVICE_UNAVAILABLE,
        "every slot is still held"
    );
    // The longest wait between tries is 10 s.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    for (status, send_id, upload) in sends {
        assert_eq!(status, StatusCode::ACCEPTED);
        let send_id = send_id.expect("send_id");
        let sent = loop {
            let status = h.get(&send_id).await.json["data"].clone();
            if status["state"] == "sent" {
                break status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "never settled: {status}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(sent["event_id"], format!("$sent-{send_id}-1"));
        assert_eq!(h.upload_state(upload).await, None, "consumed");
    }
    assert_eq!(h.sender.seen().len(), ran, "nothing was sent again");
    let mut published = 0;
    while let Ok(frame) = h.live.try_recv() {
        if matches!(frame, LiveFrame::MediaSendUpdated(s) if s.state.as_str() == "sent") {
            published += 1;
        }
    }
    assert_eq!(published, ran, "each settlement was published");
    h.cleanup().await;
}

/// ADR 0143 section 2: concurrent duplicate POSTs make one send. The second
/// waits for the first's admission and answers with its status.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_duplicates_make_one_send() {
    let h = Arc::new(harness([Script::Sent]).await);
    *h.uploads.original.lock().unwrap() = Check::Gated;
    let (a, b) = (
        h.staged(MediaUploadKind::Image).await,
        h.staged(MediaUploadKind::Image).await,
    );
    let first = tokio::spawn({
        let h = h.clone();
        async move { h.post(body(a, "t-dup")).await }
    });
    // Let the first reserve the transaction and reach its check.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = tokio::spawn({
        let h = h.clone();
        async move { h.post(body(b, "t-dup")).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !second.is_finished(),
        "the duplicate waits for the admission"
    );
    *h.uploads.original.lock().unwrap() = Check::Ok;
    h.uploads.gate.notify_one();
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.json);
    assert_eq!(second.status, StatusCode::OK, "{}", second.json);
    assert_eq!(
        first.json["data"]["send_id"],
        second.json["data"]["send_id"]
    );
    assert_eq!(h.upload_state(b).await, Some(MediaUploadState::Staged));
    h.until(first.json["data"]["send_id"].as_str().unwrap(), "sent")
        .await;
    assert_eq!(h.sender.seen().len(), 1);
    let h = Arc::into_inner(h).expect("one owner");
    h.cleanup().await;
}

/// ADR 0143 section 2: after a restart, an attempt interrupted before its
/// dispatch marker runs again from the start, and one interrupted after it
/// settles as `outcome_unknown` without being sent again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_restart_requeues_before_the_marker_and_settles_after_it() {
    let release = Arc::new(tokio::sync::Notify::new());
    let store = store().await;
    let account_id = account(&store).await;
    let before = harness_for(
        store.clone(),
        account_id,
        [Script::Hold(release.clone()), Script::Hold(release.clone())],
        true,
    )
    .await;
    let (x, y) = (
        before.staged(MediaUploadKind::Image).await,
        before.staged(MediaUploadKind::Image).await,
    );
    let held = before.post(body(x, "t-restart-held")).await;
    let held_id = held.json["data"]["send_id"].as_str().unwrap().to_owned();
    before.until(&held_id, "sending").await;
    // Write a marker for a second send by hand: it was dispatched when the
    // process died.
    let marked = before.post(body(y, "t-restart-marked")).await;
    let marked_id = marked.json["data"]["send_id"].as_str().unwrap().to_owned();
    before.until(&marked_id, "sending").await;
    let marked_uuid: Uuid = marked_id.parse().unwrap();
    assert_eq!(
        store
            .mark_media_send_dispatched(marked_uuid, 1)
            .await
            .unwrap(),
        MediaSendMarker::Written
    );
    // "Restart": drop the first instance mid-attempt, and start another.
    drop(before);
    let after = harness_for(store.clone(), account_id, [Script::Sent], true).await;
    let unknown = after.until(&marked_id, "outcome_unknown").await;
    assert_eq!(unknown["attempt"], 1);
    // The held one has no marker (the hold is before it): requeued and sent.
    let sent = after.until(&held_id, "sent").await;
    assert_eq!(sent["attempt"], 1);
    let seen = after.sender.seen();
    assert_eq!(seen.len(), 1, "only the unmarked one ran again: {seen:?}");
    assert_eq!(seen[0].send_id.to_string(), held_id);
    after.cleanup().await;
}

/// The capability is advertised once the service runs.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_capability_is_advertised() {
    let h = harness([]).await;
    let response = h.request("GET", "/v1/capabilities", None).await;
    assert_eq!(response.json["data"]["send_media_async"], true);
    h.cleanup().await;
}

/// Store the event sync would have stored for `send_id`'s first attempt:
/// from the send's own Matrix user, carrying its transaction ID.
async fn store_own_event(h: &Harness, send_id: &str) -> String {
    let send_id: Uuid = send_id.parse().unwrap();
    let record = h
        .store
        .get_media_send(h.account_id, ROOM, send_id)
        .await
        .unwrap()
        .expect("send");
    let sender = record.identity.matrix_user_id;
    let event_id = format!("$seen-{}", send_id.simple());
    let content = json!({ "msgtype": "m.image", "body": "a.png", "url": "mxc://hs/a" });
    h.store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id: ROOM,
            account_id: h.account_id,
            sender: &sender,
            origin_ts: Utc::now().timestamp_millis(),
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: json!({
                "type": "m.room.message", "event_id": event_id, "sender": sender,
                "content": content,
                "unsigned": { "transaction_id": matrix_transaction_id(send_id, 1) },
            }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("store event");
    event_id
}

/// ADR 0143 section 2: sync stored the event while the attempt waited for
/// its response, then the response was lost. The attempt settles `sent`
/// with that event, never `outcome_unknown`, and its uploads are consumed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_attempt_whose_event_is_stored_settles_sent_though_its_answer_was_lost() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut h = harness([Script::UnknownAfter(release.clone())]).await;
    let upload = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(upload, "t-seen-first")).await;
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.until(&send_id, "sending").await;
    // The marker is committed just before the worker waits.
    for _ in 0..200 {
        let record = h
            .store
            .get_media_send(h.account_id, ROOM, send_id.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        if record.dispatched_attempt == Some(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let event_id = store_own_event(&h, &send_id).await;
    release.notify_one();
    let sent = h.until(&send_id, "sent").await;
    assert_eq!(sent["event_id"], event_id.as_str());
    assert_eq!(h.upload_state(upload).await, None, "consumed");
    let states = h.states(&send_id);
    assert!(
        states.iter().all(|(_, state)| state != "outcome_unknown"),
        "{states:?}"
    );
    assert_eq!(states.last().map(|(_, s)| s.as_str()), Some("sent"));
    h.cleanup().await;
}

/// ADR 0143 section 2: an `outcome_unknown` send whose event is stored, but
/// whose reconciliation sync ingest did not record, is settled `sent` by
/// the maintenance pass and published. Waits for one maintenance tick.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_maintenance_pass_reconciles_an_unknown_send_from_its_stored_event() {
    let mut h = harness([Script::Unknown]).await;
    let upload = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(upload, "t-swept")).await;
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let unknown = h.until(&send_id, "outcome_unknown").await;
    let revision = unknown["revision"].as_i64().unwrap();
    let event_id = store_own_event(&h, &send_id).await;
    let mut sent = None;
    for _ in 0..160 {
        let status = h.get(&send_id).await;
        if status.json["data"]["state"] == "sent" {
            sent = Some(status.json["data"].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let sent = sent.expect("reconciled within a maintenance tick");
    assert_eq!(sent["event_id"], event_id.as_str());
    assert_eq!(sent["revision"], revision + 1);
    assert!(
        sent.get("reconciliation_open").is_none(),
        "outcome_unknown only"
    );
    let states = h.states(&send_id);
    assert_eq!(states.last(), Some(&(revision + 1, "sent".to_owned())));
    h.cleanup().await;
}

/// ADR 0143 section 2: the homeserver rejected the event request after the
/// marker, but the event is in the room after all, stored by sync without
/// the reconciliation being recorded. A retry finds the event: it answers
/// `200` with the send `sent`, publishes that, and sends nothing again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retry_of_a_rejected_attempt_whose_event_is_stored_is_answered_sent() {
    let mut h = harness([Script::RejectedAfterMarker(MediaAttemptFailure::retryable(
        failure_codes::RATE_LIMITED,
    ))])
    .await;
    let first = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(first, "t-rejected-seen")).await;
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed = h.until(&send_id, "failed").await;
    assert_eq!(
        failed["error"],
        json!({"code": "rate_limited", "retry_allowed": true})
    );
    let event_id = store_own_event(&h, &send_id).await;

    let replacement = h.staged(MediaUploadKind::Image).await;
    let mut retry = body(replacement, "t-rejected-seen");
    retry["retry_of"] = json!(1);
    let answered = h.post(retry).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.json);
    assert_eq!(answered.json["data"]["state"], "sent");
    assert_eq!(answered.json["data"]["attempt"], 1);
    assert_eq!(answered.json["data"]["event_id"], event_id.as_str());
    assert!(answered.json["data"].get("error").is_none());
    assert_eq!(
        h.upload_state(replacement).await,
        Some(MediaUploadState::Staged),
        "the retry claimed nothing"
    );
    let states = h.states(&send_id);
    assert_eq!(states.last().map(|(_, s)| s.as_str()), Some("sent"));
    let attempts: Vec<_> = h.sender.seen().iter().map(|s| s.attempt).collect();
    assert_eq!(attempts, [1]);
    h.cleanup().await;
}

/// Logout stops the account's sends at the dispatch boundary (ADR 0143
/// section 2; issue 1464). With the account no longer `active`, an attempt
/// running before its marker and a queued one fail retryably, their uploads
/// released for a retry after the next login. One cancelled after its
/// marker is `outcome_unknown`, its reconciliation still open for the
/// logout's drain.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_stops_running_and_queued_sends_at_the_dispatch_boundary() {
    let (before_marker, after_marker) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let mut h = harness([
        Script::Hold(before_marker.clone()),
        Script::UnknownAfter(after_marker.clone()),
    ])
    .await;
    let (a, b, c) = (
        h.staged(MediaUploadKind::Image).await,
        h.staged(MediaUploadKind::Image).await,
        h.staged(MediaUploadKind::Image).await,
    );
    let held = h.post(body(a, "t-logout-held")).await;
    let held_id = held.json["data"]["send_id"].as_str().unwrap().to_owned();
    h.until(&held_id, "sending").await;
    let marked = h.post(body(b, "t-logout-marked")).await;
    let marked_id = marked.json["data"]["send_id"].as_str().unwrap().to_owned();
    h.until(&marked_id, "sending").await;
    let marked_uuid: Uuid = marked_id.parse().unwrap();
    for _ in 0..200 {
        let row = h
            .store
            .get_media_send(h.account_id, ROOM, marked_uuid)
            .await
            .unwrap()
            .unwrap();
        if row.dispatched_attempt == Some(1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Both workers are busy: the third waits in the queue.
    let queued = h.post(body(c, "t-logout-queued")).await;
    let queued_id = queued.json["data"]["send_id"].as_str().unwrap().to_owned();
    assert_eq!(h.get(&queued_id).await.json["data"]["state"], "queued");

    h.store
        .set_account_state(h.account_id, AccountState::Deactivated)
        .await
        .unwrap();
    // Logout stops the account's sync soon after, so no worker would start
    // the queued attempt: stopping fails it itself.
    h.ready.0.lock().unwrap().clear();
    tokio::time::timeout(Duration::from_secs(5), h.sends.stop_account(h.account_id))
        .await
        .expect("stopping is bounded");

    let account_unavailable = json!({"code": "account_unavailable", "retry_allowed": true});
    for id in [&held_id, &queued_id] {
        let failed = h.get(id).await.json["data"].clone();
        assert_eq!(failed["state"], "failed", "{failed}");
        assert_eq!(failed["error"], account_unavailable);
    }
    let unknown = h.get(&marked_id).await.json["data"].clone();
    assert_eq!(unknown["state"], "outcome_unknown", "{unknown}");
    assert_eq!(unknown["reconciliation_open"], true);
    assert_eq!(h.upload_state(a).await, Some(MediaUploadState::Staged));
    assert_eq!(h.upload_state(c).await, Some(MediaUploadState::Staged));
    assert_eq!(h.upload_state(b).await, None, "consumed");
    assert!(h.uploads.removed.lock().unwrap().contains(&b));
    // Every change went out on the socket.
    let mut last = std::collections::HashMap::new();
    while let Ok(frame) = h.live.try_recv() {
        if let LiveFrame::MediaSendUpdated(status) = frame {
            last.insert(status.send_id.to_string(), status.state.as_str());
        }
    }
    for (id, state) in [
        (&held_id, "failed"),
        (&marked_id, "outcome_unknown"),
        (&queued_id, "failed"),
    ] {
        assert_eq!(last.get(id).copied(), Some(state), "{id}");
    }
    // Releasing the holds now changes nothing: those attempts are gone.
    before_marker.notify_waiters();
    after_marker.notify_waiters();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.get(&held_id).await.json["data"]["state"], "failed");
    assert_eq!(h.sender.seen().len(), 2, "the queued one never ran");
    h.cleanup().await;
}

/// An admission the logout overtakes is refused, not accepted: its claims
/// are released and nothing is queued (ADR 0143 section 2).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admission_overtaken_by_logout_is_refused_and_releases_its_claims() {
    let h = Arc::new(harness([]).await);
    *h.uploads.original.lock().unwrap() = Check::Gated;
    let upload = h.staged(MediaUploadKind::Image).await;
    let admission = tokio::spawn({
        let h = h.clone();
        async move { h.post(body(upload, "t-logout-admission")).await }
    });
    for _ in 0..200 {
        if h.upload_state(upload).await == Some(MediaUploadState::Sending) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        h.upload_state(upload).await,
        Some(MediaUploadState::Sending)
    );

    h.store
        .set_account_state(h.account_id, AccountState::Deactivated)
        .await
        .unwrap();
    *h.uploads.original.lock().unwrap() = Check::Ok;
    h.uploads.gate.notify_one();
    let refused = admission.await.unwrap();

    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.json);
    assert_eq!(h.upload_state(upload).await, Some(MediaUploadState::Staged));
    assert!(h.sender.seen().is_empty());
    let h = Arc::into_inner(h).expect("one owner");
    h.cleanup().await;
}

/// A logout and a login on a new device can both finish while an admission
/// validates its uploads. The old session's admission is not accepted: the
/// client is asked to try again, which admits it under the new session.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_admission_overtaken_by_a_new_session_is_refused_for_a_retry() {
    let h = Arc::new(harness([Script::Sent]).await);
    *h.uploads.original.lock().unwrap() = Check::Gated;
    let upload = h.staged(MediaUploadKind::Image).await;
    let admission = tokio::spawn({
        let h = h.clone();
        async move { h.post(body(upload, "t-new-session")).await }
    });
    for _ in 0..200 {
        if h.upload_state(upload).await == Some(MediaUploadState::Sending) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        h.upload_state(upload).await,
        Some(MediaUploadState::Sending)
    );

    h.store
        .set_account_state(h.account_id, AccountState::Deactivated)
        .await
        .unwrap();
    h.store
        .set_account_matrix_session(h.account_id, "NEWDEVICE", "token", "key")
        .await
        .unwrap();
    h.store
        .set_account_state(h.account_id, AccountState::Active)
        .await
        .unwrap();
    *h.uploads.original.lock().unwrap() = Check::Ok;
    h.uploads.gate.notify_one();
    let refused = admission.await.unwrap();

    assert_eq!(
        refused.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        refused.json
    );
    assert_eq!(h.upload_state(upload).await, Some(MediaUploadState::Staged));
    let again = h.post(body(upload, "t-new-session")).await;
    assert_eq!(again.status, StatusCode::ACCEPTED, "{}", again.json);
    let send_id = again.json["data"]["send_id"].as_str().unwrap().to_owned();
    h.until(&send_id, "sent").await;
    assert_eq!(h.sender.seen()[0].device_id, "NEWDEVICE");
    let h = Arc::into_inner(h).expect("one owner");
    h.cleanup().await;
}

/// Review finding (#1552): logout's state change can land before its stop
/// blocks the account. The store refuses the marker then, and the ledger
/// says the session ended, which the dispatch guard reads as the account
/// being unavailable rather than as an internal failure.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_marker_after_the_logout_state_change_is_refused_as_session_ended() {
    let release = Arc::new(tokio::sync::Notify::new());
    let refused = Arc::new(Mutex::new(None));
    let h = harness([Script::MarkAfter(release.clone(), refused.clone())]).await;
    let upload = h.staged(MediaUploadKind::Image).await;
    let accepted = h.post(body(upload, "t-session-ended")).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.json);
    let send_id = accepted.json["data"]["send_id"]
        .as_str()
        .unwrap()
        .to_owned();
    h.until(&send_id, "sending").await;

    // Logout's first step, with its stop not yet begun.
    h.store
        .set_account_state(h.account_id, AccountState::Deactivated)
        .await
        .unwrap();
    release.notify_one();
    h.until(&send_id, "failed").await;

    assert_eq!(*refused.lock().unwrap(), Some(LedgerError::SESSION_ENDED));
    h.cleanup().await;
}
