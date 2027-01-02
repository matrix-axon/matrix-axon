//! Handler tests for the M6 mutation routes.
//!
//! These drive the real router with a [`StubSender`] in place of the SDK
//! gateway, so they assert routing, request decoding, the success envelope, and
//! `SendError` → HTTP-status mapping **without** a homeserver. `AppState` needs a
//! `Store` to build, so like the other API tests they connect to Postgres and
//! are `#[ignore]`d by default:
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-api --test mutations -- --ignored
//! ```

mod common;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn message_send_receipts_replay_success_and_fence_unknown_delivery() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@receipt-{}:localhost", Uuid::new_v4()),
            "https://localhost",
        )
        .await
        .unwrap();
    let path = format!("/v1/accounts/{}/rooms/!room:localhost", account.account_id);
    let txn_id = Uuid::new_v4();
    let status_path = format!("{path}/send-status/{txn_id}");
    let request = json!({"kind":"text","message":{"body":"thread reply","thread_root":"$thread","reply_to":"$parent","url_previews":[]}});
    let first = Arc::new(StubSender::ok("$delivered"));
    let router = app(store.clone(), first.clone());
    let missing = send(&router, "GET", &status_path, None).await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    assert_eq!(missing.1["error"]["code"], "message_send_not_found");
    assert_eq!(
        send(&router, "POST", &status_path, Some(request.clone()))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(first.calls().len(), 1);
    assert_eq!(first.txn_ids().len(), 1);
    assert!(first.txn_ids()[0]
        .as_deref()
        .unwrap()
        .starts_with(axon_core::MESSAGE_SEND_TXN_PREFIX));

    let second = Arc::new(StubSender::failing(Outcome::Upstream(
        "response lost".into(),
    )));
    let restarted = app(store, second.clone());
    let receipt = send(&restarted, "GET", &status_path, None).await;
    assert_eq!(receipt.0, StatusCode::OK);
    assert_eq!(receipt.1["data"]["event_id"], "$delivered");
    let replay = send(&restarted, "POST", &status_path, Some(request)).await;
    assert_eq!(replay.1["data"]["event_id"], "$delivered");
    let changed = json!({"kind":"text","message":{"body":"different"}});
    assert_eq!(
        send(&restarted, "POST", &status_path, Some(changed))
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert!(second.calls().is_empty());

    let missing_account = format!(
        "/v1/accounts/{}/rooms/!room:localhost/send-status/{txn_id}",
        Uuid::new_v4()
    );
    let response = send(
        &restarted,
        "POST",
        &missing_account,
        Some(json!({"kind":"text","message":{"body":"unknown account"}})),
    )
    .await;
    assert_eq!(response.0, StatusCode::NOT_FOUND);
    assert!(second.calls().is_empty());

    let unknown = format!("{path}/send-status/{}", Uuid::new_v4());
    let request =
        json!({"kind":"sticker","message":{"body":"uncertain","url":"mxc://localhost/sticker"}});
    for _ in 0..2 {
        let response = send(&restarted, "POST", &unknown, Some(request.clone())).await;
        assert_eq!(response.0, StatusCode::CONFLICT);
        assert_eq!(response.1["error"]["code"], "send_outcome_unconfirmed");
    }
    assert_eq!(second.calls().len(), 1);
    assert!(second.txn_ids()[0]
        .as_deref()
        .unwrap()
        .starts_with(axon_core::MESSAGE_SEND_TXN_PREFIX));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn message_send_receipt_releases_pre_dispatch_refusals() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@receipt-{}:localhost", Uuid::new_v4()),
            "https://localhost",
        )
        .await
        .unwrap();
    let path = format!("/v1/accounts/{}/rooms/!room:localhost", account.account_id);
    let success = Arc::new(StubSender::ok("$delivered"));
    let working = app(store.clone(), success.clone());

    for (outcome, status, previews) in [
        (
            Outcome::Unavailable("account disconnected".into()),
            StatusCode::SERVICE_UNAVAILABLE,
            None,
        ),
        (
            Outcome::Invalid("invalid reply".into()),
            StatusCode::BAD_REQUEST,
            None,
        ),
        (
            Outcome::PreDispatchUpstream("room encryption lookup failed".into()),
            StatusCode::BAD_GATEWAY,
            Some(json!([])),
        ),
    ] {
        let txn = Uuid::new_v4();
        let mut body = json!({"body": "text", "txn_id": txn});
        if let Some(previews) = previews {
            body["url_previews"] = previews;
        }
        let sender = Arc::new(StubSender::failing(outcome));
        let failing = app(store.clone(), sender.clone());
        assert_eq!(
            send(
                &failing,
                "POST",
                &format!("{path}/send"),
                Some(body.clone())
            )
            .await
            .0,
            status
        );
        assert_eq!(
            send(&working, "GET", &format!("{path}/send-status/{txn}"), None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&working, "POST", &format!("{path}/send"), Some(body))
                .await
                .0,
            StatusCode::OK
        );
        let ids = sender.txn_ids();
        assert_eq!(ids.len(), 1);
        assert!(ids[0]
            .as_deref()
            .unwrap()
            .starts_with(axon_core::MESSAGE_SEND_TXN_PREFIX));
        assert_ne!(ids[0], *success.txn_ids().last().unwrap());
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn message_send_receipt_releases_after_internal_preview_claim_failure() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@receipt-{}:localhost", Uuid::new_v4()),
            "https://localhost",
        )
        .await
        .unwrap();
    let path = format!("/v1/accounts/{}/rooms/!room:localhost", account.account_id);
    let txn = Uuid::new_v4();
    let request = json!({
        "body": "https://example.org",
        "txn_id": txn,
        "url_previews": [{
            "matched_url": "https://example.org",
            "image_upload_id": Uuid::new_v4(),
        }],
    });
    let sender = Arc::new(StubSender::ok("$delivered"));
    let failing = app_with_uploads(
        store.clone(),
        sender.clone(),
        Arc::new(StubUploads::failing(UploadOutcome::Internal(
            "could not read staged image".into(),
        ))),
    );
    let response = send(
        &failing,
        "POST",
        &format!("{path}/send"),
        Some(request.clone()),
    )
    .await;
    assert_eq!(response.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(sender.calls().is_empty());

    let working = app(store, sender.clone());
    let receipt = send(&working, "GET", &format!("{path}/send-status/{txn}"), None).await;
    assert_eq!(receipt.0, StatusCode::NOT_FOUND);
    assert_eq!(receipt.1["error"]["code"], "message_send_not_found");
    let retry = send(&working, "POST", &format!("{path}/send"), Some(request)).await;
    assert_eq!(retry.0, StatusCode::OK);
    assert_eq!(retry.1["data"]["event_id"], "$delivered");
    assert_eq!(sender.calls().len(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn media_send_status_requires_exact_own_event_in_the_room() {
    let store = store().await;
    let sender = format!("@media-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&sender, "https://localhost")
        .await
        .unwrap()
        .account_id;
    let room = "!room:localhost";
    let txn = Uuid::new_v4().to_string().to_uppercase();
    let status_path = format!("/v1/accounts/{account_id}/rooms/{room}/send-media/status");
    let path = format!("{status_path}/{txn}");
    let router = app(store.clone(), Arc::new(StubSender::ok("$unused")));
    let matrix_txn = axon_core::media::media_transaction_id(room, &txn);

    for (event_room, event_sender, event_txn, expected) in [
        (
            "!elsewhere:localhost",
            sender.as_str(),
            matrix_txn.as_str(),
            StatusCode::CONFLICT,
        ),
        (
            room,
            "@another:localhost",
            matrix_txn.as_str(),
            StatusCode::CONFLICT,
        ),
        (
            room,
            sender.as_str(),
            "another-transaction",
            StatusCode::CONFLICT,
        ),
        (room, sender.as_str(), matrix_txn.as_str(), StatusCode::OK),
    ] {
        let event_id = format!("${}", Uuid::new_v4());
        store
            .upsert_event(&axon_store::NewEvent {
                event_id: &event_id,
                room_id: event_room,
                account_id,
                sender: event_sender,
                origin_ts: 1,
                event_type: "m.room.message",
                content: None,
                raw_event: json!({"unsigned": {"transaction_id": event_txn}}),
                megolm_session_id: None,
                redacts: None,
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        let reply = send(&router, "GET", &path, None).await;
        assert_eq!(reply.0, expected);
        if expected == StatusCode::OK {
            assert_eq!(reply.1["data"]["event_id"], event_id);
        }
    }
    for (txn, expected) in [
        (txn.to_lowercase(), StatusCode::CONFLICT),
        ("valid.NATIVE~id".into(), StatusCode::CONFLICT),
        ("invalid%20id".into(), StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            send(&router, "GET", &format!("{status_path}/{txn}"), None)
                .await
                .0,
            expected
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn saturated_preview_uploads_do_not_block_text_opt_out_or_other_accounts() {
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let sender = Arc::new(StubSender::ok("$preview").with_preview_gate(gate.clone()));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads);
    let account = Uuid::new_v4();
    let other = Uuid::new_v4();
    let mut tasks = Vec::new();
    for (owner, image, empty) in [
        (account, true, false),
        (account, true, false),
        (account, true, false),
        (account, true, false),
        (account, false, true),
        (account, false, false),
        (other, true, false),
    ] {
        let mut preview = json!({"matched_url":"https://example.org"});
        if image {
            preview["image_upload_id"] = json!(Uuid::new_v4());
        }
        let body = json!({"body":"https://example.org", "url_previews":if empty {json!([])} else {json!([preview])}});
        let router = app.clone();
        tasks.push(tokio::spawn(async move {
            send(
                &router,
                "POST",
                &format!("/v1/accounts/{owner}/rooms/!room:localhost/send"),
                Some(body),
            )
            .await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), gate.0.notified())
            .await
            .expect("request reached sender despite occupied slots");
    }
    gate.1.notify_waiters();
    for task in tasks {
        assert_eq!(task.await.unwrap().0, StatusCode::OK);
    }
    assert_eq!(sender.calls().len(), 7);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn later_preview_claim_failure_releases_only_earlier_owned_claims() {
    let sender = Arc::new(StubSender::ok("$must-not-send"));
    let uploads = Arc::new(StubUploads::ok());
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    uploads.reject_claim_for(second);
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account = Uuid::new_v4();
    let (status, _) = send(&app,"POST",&format!("/v1/accounts/{account}/rooms/!room:localhost/send"),Some(json!({"body":"https://example.org/a https://example.org/b","url_previews":[{"matched_url":"https://example.org/a","image_upload_id":first},{"matched_url":"https://example.org/b","image_upload_id":second}]}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(uploads.claims(), vec![(account, first), (account, second)]);
    assert_eq!(uploads.releases(), vec![(account, first)]);
    assert!(uploads.completes().is_empty());
    assert!(sender.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bundled_previews_are_explicit_and_consumed_with_the_parent_message() {
    let sender = Arc::new(StubSender::ok("$preview"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account = Uuid::new_v4();
    let image = Uuid::new_v4();
    let media = Uuid::new_v4();
    let previews =
        json!([{"matched_url":"https://example.org", "title":"Example", "image_upload_id":image}]);
    for (route, body) in [
        (
            "send",
            json!({"body":"https://example.org", "url_previews":previews}),
        ),
        (
            "send-media",
            json!({"upload_id":media,"caption":"https://example.org","url_previews":previews}),
        ),
        ("send", json!({"body":"no card","url_previews":[]})),
    ] {
        let (status, _) = send(
            &app,
            "POST",
            &format!("/v1/accounts/{account}/rooms/!room:localhost/{route}"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let calls = sender.calls();
    assert_eq!(calls.len(), 3);
    assert!(
        matches!(&calls[0], Call::SendPreviews { previews, attachment: None, .. } if previews.len()==1 && previews[0].1)
    );
    assert!(matches!(
        &calls[1],
        Call::SendPreviews {
            attachment: Some(_),
            ..
        }
    ));
    assert!(matches!(&calls[2], Call::SendPreviews { previews, .. } if previews.is_empty()));
    assert_eq!(
        uploads.claims(),
        vec![(account, image), (account, image), (account, media)]
    );
    assert_eq!(uploads.completes(), uploads.claims());
    assert!(uploads.releases().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_or_oversized_preview_sends_never_claim_or_dispatch() {
    let sender = Arc::new(StubSender::ok("$must-not-send"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/link-preview-contract.json")).unwrap();
    for case in fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] != 200)
    {
        let (status, _) = send(
            &app,
            "POST",
            "/v1/accounts/00000000-0000-0000-0000-000000000000/rooms/!room:localhost/send",
            Some(case["request"].clone()),
        )
        .await;
        assert_eq!(
            status.as_u16() as u64,
            case["status"].as_u64().unwrap(),
            "{}",
            case["name"]
        );
    }
    assert!(sender.calls().is_empty());
    assert!(uploads.claims().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_preview_send_releases_all_owned_uploads() {
    let sender = Arc::new(StubSender::failing(Outcome::Upstream(
        "response lost".into(),
    )));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account = Uuid::new_v4();
    let (status, _) = send(&app,"POST",&format!("/v1/accounts/{account}/rooms/!room:localhost/send"),Some(json!({"body":"https://example.org", "url_previews":[{"matched_url":"https://example.org","image_upload_id":Uuid::new_v4()}]}))).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(uploads.releases(), uploads.claims());
    assert!(uploads.completes().is_empty());
    assert_eq!(sender.calls().len(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn http_cancellation_does_not_abandon_preview_claim_bookkeeping() {
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let sender = Arc::new(StubSender::ok("$sent").with_preview_gate(gate.clone()));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let pending = tokio::spawn(async move {
        send(&app,"POST","/v1/accounts/00000000-0000-0000-0000-000000000000/rooms/!room:localhost/send",Some(json!({"body":"https://example.org","url_previews":[{"matched_url":"https://example.org","image_upload_id":Uuid::new_v4()}]}))).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), gate.0.notified())
        .await
        .unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    gate.1.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while uploads.completes().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(uploads.completes(), uploads.claims());
    assert!(uploads.releases().is_empty());
    assert_eq!(sender.calls().len(), 1);
}

use std::sync::Arc;

use axon_api::{AppState, MediaAttachment, MediaSendKind, MessageSender, StagedUploadService};
use axon_core::insecure_devices::SendTrustRefusal;
use axon_store::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{
    Call, Outcome, StubDeviceList, StubLifecycle, StubMediaProxy, StubSender, StubTokenVerifier,
    StubTrust, StubUploads, StubVerification, UploadOutcome, TEST_TOKEN,
};
use serde_json::{json, Value};
use tower::ServiceExt; // for `oneshot`
use uuid::Uuid;

async fn store() -> Store {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
    Store::connect(&url, 5).await.expect("connect + migrate")
}

/// Build the router around a given sender. The live bus and lifecycle port are
/// unused here.
fn app(store: Store, sender: Arc<dyn MessageSender>) -> axum::Router {
    app_with_uploads(store, sender, Arc::new(StubUploads::ok()))
}

fn app_with_uploads(
    store: Store,
    sender: Arc<dyn MessageSender>,
    uploads: Arc<dyn StagedUploadService>,
) -> axum::Router {
    axon_api::router(state_with_uploads(store, sender, uploads))
}

fn state_with_uploads(
    store: Store,
    sender: Arc<dyn MessageSender>,
    uploads: Arc<dyn StagedUploadService>,
) -> AppState {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let lifecycle = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let verify = Arc::new(StubVerification::ok("$unused-flow"));
    let trust = Arc::new(StubTrust::ok());
    let devices = Arc::new(StubDeviceList::ok());
    let verifier = Arc::new(StubTokenVerifier::ok());
    let media = Arc::new(StubMediaProxy);
    AppState::new(
        store, live, sender, lifecycle, verify, trust, devices, verifier, media, None,
    )
    .with_staged_uploads(uploads)
}

/// Issue a request (optional JSON body) and return `(status, parsed body)`. Every
/// request carries the bearer token the auth gate (M7b) requires.
async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {TEST_TOKEN}"));
    let req = match body {
        Some(v) => builder
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => {
            builder = builder.header("content-length", "0");
            builder.body(Body::empty()).unwrap()
        }
    };
    let resp = app.clone().oneshot(req).await.expect("request");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    (status, json)
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_reports_recorded_room_key_exclusions() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@withheld-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room = "!room:localhost";
    let app = app(store.clone(), Arc::new(StubSender::ok("$sent")));
    let uri = format!("/v1/accounts/{account}/rooms/{room}/send");
    let body = json!({"body":"hello"});
    let (status, response) = send(&app, "POST", &uri, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response, json!({"data":{"event_id":"$sent"}}));

    store
        .record_outgoing_room_key_withheld(account, room, "$sent", (3, 2))
        .await
        .unwrap();
    let (status, response) = send(&app, "POST", &uri, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        json!({"data":{"event_id":"$sent","room_key_withheld":{"device_count":3,"user_count":2}}})
    );
    store.delete_account_row(account).await.unwrap();
}

/// An edit's previews (ADR 0132 section 8): `keep` entries and new ones reach
/// the sender in order, new images are claimed and then consumed, and the
/// message's current content comes from the store.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn edit_previews_reach_the_sender_with_the_stored_message() {
    let store = store().await;
    let account = store
        .upsert_account(
            &format!("@edit-previews-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id;
    let room = format!("!edit-previews-{}:localhost", Uuid::new_v4());
    let event_id = format!("$edit-previews-{}:localhost", Uuid::new_v4());
    let content = json!({
        "msgtype": "m.text",
        "body": "https://a.example/ https://b.example/",
        "m.url_previews": [{"matrix:matched_url": "https://a.example/"}]
    });
    store
        .upsert_event(&axon_store::NewEvent {
            event_id: &event_id,
            room_id: &room,
            account_id: account,
            sender: "@me:localhost",
            origin_ts: 1,
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: json!({"type": "m.room.message", "content": content}),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: Some("https://a.example/ https://b.example/"),
        })
        .await
        .unwrap();
    let sender = Arc::new(StubSender::ok("$replacement"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender.clone(), uploads.clone());
    let image = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account}/rooms/{room}/events/{event_id}");
    let body = "https://a.example/ https://b.example/";
    for previews in [
        json!([
            {"matched_url": "https://a.example/", "keep": true},
            {"matched_url": "https://b.example/", "title": "B", "image_upload_id": image}
        ]),
        json!([]),
        Value::Null,
    ] {
        let mut request = json!({"body": body});
        if !previews.is_null() {
            request["url_previews"] = previews;
        }
        let (status, response) = send(&app, "PUT", &uri, Some(request)).await;
        assert_eq!(status, StatusCode::OK, "{response}");
    }
    // Another room's event of the same id is not this message.
    let (status, _) = send(
        &app,
        "PUT",
        &format!("/v1/accounts/{account}/rooms/!other:localhost/events/{event_id}"),
        Some(json!({"body": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let edits: Vec<_> = sender
        .calls()
        .into_iter()
        .map(|call| match call {
            Call::Edit {
                previews, current, ..
            } => (previews, current),
            other => panic!("unexpected call {other:?}"),
        })
        .collect();
    assert_eq!(
        edits,
        vec![
            (
                Some(vec![
                    "keep https://a.example/".to_owned(),
                    "new https://b.example/ +image".to_owned()
                ]),
                Some(content.clone())
            ),
            (Some(vec![]), Some(content.clone())),
            (None, Some(content)),
            (None, None),
        ]
    );
    assert_eq!(uploads.claims(), vec![(account, image)]);
    assert_eq!(uploads.completes(), uploads.claims());
    assert!(uploads.releases().is_empty());
}

/// An explicit list is checked before any claim or dispatch.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_edit_previews_never_claim_or_dispatch() {
    let sender = Arc::new(StubSender::ok("$must-not-send"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let uri = "/v1/accounts/00000000-0000-0000-0000-000000000000/rooms/!room:localhost/events/$e";
    let image = Uuid::new_v4();
    let nine: Vec<Value> = (0..9)
        .map(|n| json!({"matched_url": format!("https://a.example/{n}"), "keep": true}))
        .collect();
    for (name, request, want) in [
        (
            "keep false",
            json!({"body": "https://a.example/", "url_previews": [{"matched_url": "https://a.example/", "keep": false}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "kept link not in the body",
            json!({"body": "text", "url_previews": [{"matched_url": "https://a.example/", "keep": true}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "new link not in the body",
            json!({"body": "text", "url_previews": [{"matched_url": "https://a.example/", "image_upload_id": image}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "the same link twice",
            json!({"body": "https://a.example/", "url_previews": [
                {"matched_url": "https://a.example/", "keep": true},
                {"matched_url": "https://a.example/", "image_upload_id": image}
            ]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "keep with metadata",
            json!({"body": "https://a.example/", "url_previews": [{"matched_url": "https://a.example/", "keep": true, "title": "t"}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "more than eight",
            json!({"body": (0..9).map(|n| format!("https://a.example/{n}")).collect::<Vec<_>>().join(" "), "url_previews": nine}),
            StatusCode::BAD_REQUEST,
        ),
        (
            "too large",
            json!({"body": format!("https://a.example/ {}", "x".repeat(41 * 1024)), "url_previews": [{"matched_url": "https://a.example/", "image_upload_id": image}]}),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let (status, body) = send(&app, "PUT", uri, Some(request)).await;
        assert_eq!(status, want, "{name}: {body}");
    }
    assert!(sender.calls().is_empty());
    assert!(uploads.claims().is_empty());
}

/// A `keep` entry for a link another device removed is a 409 that sends
/// nothing, and the edit's new image goes back for a retry.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn previews_changed_is_a_409_that_releases_the_uploads() {
    let sender = Arc::new(StubSender::failing(Outcome::PreviewsChanged));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let image = Uuid::new_v4();
    let (status, body) = send(
        &app,
        "PUT",
        "/v1/accounts/00000000-0000-0000-0000-000000000000/rooms/!room:localhost/events/$e",
        Some(
            json!({"body": "https://a.example/ https://b.example/", "url_previews": [
                {"matched_url": "https://a.example/", "keep": true},
                {"matched_url": "https://b.example/", "image_upload_id": image}
            ]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "previews_changed");
    assert_eq!(uploads.releases(), uploads.claims());
    assert!(uploads.completes().is_empty());
}

/// `GET /v1/capabilities` tells a client that edits keep previews (ADR 0132),
/// which upload kinds staging accepts, and that `send-media` takes `info`,
/// `thumbnail_upload_id` and `txn_id` (ADR 0142 section 1); an older server's
/// 404, or a missing field, means it does not. Asynchronous sends are
/// advertised only when the binary runs them (ADR 0143 section 1), which this
/// router does not.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn capabilities_report_edit_url_previews_and_media_upload_kinds() {
    let app = app(store().await, Arc::new(StubSender::ok("$unused")));
    let (status, body) = send(&app, "GET", "/v1/capabilities", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"data": {
            "edit_url_previews": true,
            "media_upload_kinds": ["image", "file", "video", "audio"],
            "send_media_thumbnails": true,
            "send_media_async": false,
            "message_send_receipts": true,
            "polls": true,
            "image_pack_management": true,
        }})
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn mutations_route_to_sender_and_envelope_result() {
    let store = store().await;
    let stub = Arc::new(StubSender::ok("$created:localhost"));
    let app = app(store, stub.clone());

    let account_id = Uuid::new_v4();
    let room_id = "!room:localhost";
    let event_id = "$target:localhost";

    // send
    let (status, body) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/send"),
        Some(json!({ "body": "hello" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$created:localhost");

    // edit
    let (status, _) = send(
        &app,
        "PUT",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}"),
        Some(json!({ "body": "edited" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // redact with a reason
    let (status, _) = send(
        &app,
        "DELETE",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}?reason=spam"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // react
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}/reactions"),
        Some(json!({ "key": "👍" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Each handler routed to the matching MessageSender call with the path/body args.
    assert_eq!(
        stub.calls(),
        vec![
            Call::Send {
                account_id,
                room_id: room_id.to_owned(),
                body: "hello".to_owned(),
                formatted: None,
                reply_to: None,
                thread_root: None,
            },
            Call::Edit {
                account_id,
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                body: "edited".to_owned(),
                formatted: None,
                previews: None,
                current: None,
            },
            Call::Redact {
                account_id,
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                reason: Some("spam".to_owned()),
            },
            Call::React {
                account_id,
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                key: "👍".to_owned(),
                shortcode: None,
            },
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_claims_sends_and_completes_upload() {
    let store = store().await;
    let sender = Arc::new(StubSender::ok("$media:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender.clone(), uploads.clone());

    let account_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    let room_id = "!room:localhost";

    let (status, body) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/send-media"),
        Some(json!({
            "upload_id": upload_id,
            "caption": "look",
            "reply_to": "$reply:localhost",
            "thread_root": "$root:localhost",
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$media:localhost");
    assert_eq!(uploads.claims(), vec![(account_id, upload_id)]);
    assert_eq!(uploads.completes(), vec![(account_id, upload_id)]);
    assert!(uploads.releases().is_empty());
    assert_eq!(
        sender.calls(),
        vec![Call::SendMedia {
            account_id,
            room_id: room_id.to_owned(),
            attachment: MediaAttachment {
                kind: MediaSendKind::Image,
                filename: "photo.png".to_owned(),
                content_type: Some("image/png".to_owned()),
                size_bytes: 3,
                body: axon_core::AttachmentBody::Bytes(b"abc".to_vec()),
                width: None,
                height: None,
                duration_ms: None,
                thumbnail: None,
            },
            caption: Some("look".to_owned()),
            formatted: None,
            reply_to: Some("$reply:localhost".to_owned()),
            thread_root: Some("$root:localhost".to_owned()),
        }]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_refuses_a_malformed_relation_before_claiming() {
    let sender = Arc::new(StubSender::ok("$media:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let uri = format!(
        "/v1/accounts/{}/rooms/!room:localhost/send-media",
        Uuid::new_v4()
    );
    for request in [
        json!({ "upload_id": Uuid::new_v4(), "reply_to": "reply" }),
        json!({ "upload_id": Uuid::new_v4(), "thread_root": "!room:localhost" }),
        json!({ "upload_id": Uuid::new_v4(), "thread_root": "root", "url_previews": [] }),
    ] {
        let (status, body) = send(&app, "POST", &uri, Some(request)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert!(uploads.claims().is_empty());
    assert!(sender.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn custom_reaction_name_is_validated_and_forwarded() {
    let sender = Arc::new(StubSender::ok("$named:localhost"));
    let app = app(store().await, sender.clone());
    let account_id = Uuid::new_v4();
    let uri = format!(
        "/v1/accounts/{account_id}/rooms/!room:localhost/events/$event:localhost/reactions"
    );
    let (status, _) = send(
        &app,
        "POST",
        &uri,
        Some(json!({
            "key": "mxc://example.org/custom", "shortcode": "\u{00a0}allthethings\u{feff}"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        sender.calls(),
        vec![Call::React {
            account_id,
            room_id: "!room:localhost".into(),
            event_id: "$event:localhost".into(),
            key: "mxc://example.org/custom".into(),
            shortcode: Some("allthethings".into()),
        }]
    );
    for body in [
        json!({"key": "👍", "shortcode": "pretend"}),
        json!({"key": "mxc://example.org/custom", "shortcode": "\u{a0}\u{feff}"}),
        json!({"key": "mxc://example.org/custom", "shortcode": "bad\u{85}name"}),
        json!({"key": "mxc://example.org/custom", "shortcode": "é".repeat(51)}),
    ] {
        assert_eq!(
            send(&app, "POST", &uri, Some(body)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(sender.calls().len(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_releases_upload_after_sender_failure() {
    let store = store().await;
    let sender = Arc::new(StubSender::failing(Outcome::Upstream("homeserver".into())));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender, uploads.clone());

    let account_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    let (status, body) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/!room:localhost/send-media"),
        Some(json!({ "upload_id": upload_id })),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["code"], "bad_gateway");
    assert_eq!(uploads.claims(), vec![(account_id, upload_id)]);
    assert!(uploads.completes().is_empty());
    assert_eq!(uploads.releases(), vec![(account_id, upload_id)]);
}

/// The send-media 409 contract: a trust refusal sent nothing, so the
/// request's uploads are released for a retry, unlike a `txn_id` conflict,
/// which keeps them (ADR 0136).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_releases_upload_after_a_trust_refusal() {
    let store = store().await;
    let sender = Arc::new(StubSender::failing(Outcome::TrustRefused(
        SendTrustRefusal::VerifiedUserChangedIdentity(vec!["@amy:localhost".into()]),
    )));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender, uploads.clone());

    let account_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    let (status, body) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/!room:localhost/send-media"),
        Some(json!({ "upload_id": upload_id })),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "verified_user_changed_identity");
    assert_eq!(body["user_ids"], json!(["@amy:localhost"]));
    assert_eq!(uploads.claims(), vec![(account_id, upload_id)]);
    assert!(uploads.completes().is_empty());
    assert_eq!(uploads.releases(), vec![(account_id, upload_id)]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_formatted_caption_reaches_the_sender() {
    let store = store().await;
    let sender = Arc::new(StubSender::ok("$media:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender.clone(), uploads.clone());

    let account_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/!room:localhost/send-media"),
        Some(json!({
            "upload_id": upload_id,
            "caption": "a **cat**",
            "format": "org.matrix.custom.html",
            "formatted_body": "a <strong>cat</strong>",
        })),
    )
    .await;

    // Issue #237: the caption's HTML is no longer dropped at the API boundary.
    assert_eq!(status, StatusCode::OK);
    let calls = sender.calls();
    let [Call::SendMedia {
        caption, formatted, ..
    }] = calls.as_slice()
    else {
        panic!("expected one media send, got {calls:?}");
    };
    assert_eq!(caption.as_deref(), Some("a **cat**"));
    assert_eq!(
        formatted.clone(),
        Some((
            "org.matrix.custom.html".to_owned(),
            "a <strong>cat</strong>".to_owned(),
        ))
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_empty_caption_reaches_the_sender_as_none() {
    let store = store().await;
    let sender = Arc::new(StubSender::ok("$media:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender.clone(), uploads.clone());

    let account_id = Uuid::new_v4();
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/!room:localhost/send-media"),
        Some(json!({ "upload_id": Uuid::new_v4(), "caption": "" })),
    )
    .await;

    // Matching the edit path: an empty caption is no caption, so the staged
    // filename stays the event body instead of an empty one.
    assert_eq!(status, StatusCode::OK);
    let calls = sender.calls();
    let [Call::SendMedia { caption, .. }] = calls.as_slice() else {
        panic!("expected one media send, got {calls:?}");
    };
    assert_eq!(caption.as_deref(), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_invalid_formatting_is_400_and_keeps_the_upload() {
    let store = store().await;
    let sender = Arc::new(StubSender::ok("$media:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account_id}/rooms/!room:localhost/send-media");

    for body in [
        // Formatting with no caption: Matrix formats only a caption.
        json!({
            "upload_id": Uuid::new_v4(),
            "format": "org.matrix.custom.html",
            "formatted_body": "<strong>hi</strong>",
        }),
        // An empty caption is no caption, so this is the same request.
        json!({
            "upload_id": Uuid::new_v4(),
            "caption": "",
            "format": "org.matrix.custom.html",
            "formatted_body": "<strong>hi</strong>",
        }),
        // Half of the pair.
        json!({
            "upload_id": Uuid::new_v4(),
            "caption": "hi",
            "formatted_body": "<strong>hi</strong>",
        }),
        // An unrecognized format.
        json!({
            "upload_id": Uuid::new_v4(),
            "caption": "hi",
            "format": "text/markdown",
            "formatted_body": "**hi**",
        }),
    ] {
        let (status, err) = send(&app, "POST", &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(err["error"]["code"], "bad_request", "{body}");
    }

    // Rejected before the claim, so no staged upload was consumed or released.
    assert!(uploads.claims().is_empty());
    assert!(uploads.releases().is_empty());
    assert!(sender.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_error_maps_to_status() {
    let store = store().await;
    let account_id = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account_id}/rooms/!r:localhost/send");

    let cases = [
        (
            Outcome::NotFound("x".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            Outcome::Forbidden("x".into()),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            Outcome::Unavailable("x".into()),
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        ),
        (
            Outcome::Invalid("x".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            Outcome::Upstream("x".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
        (
            // ADR 0030 decision #4, issue #241: a send-mutation timeout is a
            // distinct 504, not folded into the 502 `Upstream` case above.
            Outcome::Timeout("x".into()),
            StatusCode::GATEWAY_TIMEOUT,
            "gateway_timeout",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = app(store.clone(), Arc::new(StubSender::failing(outcome)));
        let (status, body) = send(&app, "POST", &uri, Some(json!({ "body": "hi" }))).await;
        assert_eq!(status, want_status);
        assert_eq!(body["error"]["code"], want_code);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn malformed_body_is_enveloped_400_and_skips_sender() {
    let store = store().await;
    let stub = Arc::new(StubSender::ok("$created:localhost"));
    let app = app(store, stub.clone());
    let account_id = Uuid::new_v4();

    // Missing the required `body` field → JSON decode failure.
    let (status, err) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/!r:localhost/send"),
        Some(json!({ "wrong": "field" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");
    // The body never decoded, so the sender was not invoked.
    assert!(stub.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn formatted_fields_reach_the_sender() {
    let store = store().await;
    let stub = Arc::new(StubSender::ok("$created:localhost"));
    let app = app(store, stub.clone());

    let account_id = Uuid::new_v4();
    let room_id = "!room:localhost";
    let event_id = "$target:localhost";

    // send with format + formatted_body
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/send"),
        Some(json!({
            "body": "hello",
            "format": "org.matrix.custom.html",
            "formatted_body": "<strong>hello</strong>",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // edit with format + formatted_body
    let (status, _) = send(
        &app,
        "PUT",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}"),
        Some(json!({
            "body": "edited",
            "format": "org.matrix.custom.html",
            "formatted_body": "<em>edited</em>",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        stub.calls(),
        vec![
            Call::Send {
                account_id,
                room_id: room_id.to_owned(),
                body: "hello".to_owned(),
                formatted: Some((
                    "org.matrix.custom.html".to_owned(),
                    "<strong>hello</strong>".to_owned(),
                )),
                reply_to: None,
                thread_root: None,
            },
            Call::Edit {
                account_id,
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                body: "edited".to_owned(),
                formatted: Some((
                    "org.matrix.custom.html".to_owned(),
                    "<em>edited</em>".to_owned(),
                )),
                previews: None,
                current: None,
            },
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reply_and_thread_fields_reach_the_sender() {
    let store = store().await;
    let stub = Arc::new(StubSender::ok("$created:localhost"));
    let app = app(store, stub.clone());

    let account_id = Uuid::new_v4();
    let room_id = "!room:localhost";

    // A plain reply: reply_to set, thread_root absent.
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/send"),
        Some(json!({ "body": "a reply", "reply_to": "$target:localhost" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A thread message: thread_root set (reply_to may also be set).
    let (status, _) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/send"),
        Some(json!({ "body": "in thread", "thread_root": "$root:localhost" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        stub.calls(),
        vec![
            Call::Send {
                account_id,
                room_id: room_id.to_owned(),
                body: "a reply".to_owned(),
                formatted: None,
                reply_to: Some("$target:localhost".to_owned()),
                thread_root: None,
            },
            Call::Send {
                account_id,
                room_id: room_id.to_owned(),
                body: "in thread".to_owned(),
                formatted: None,
                reply_to: None,
                thread_root: Some("$root:localhost".to_owned()),
            },
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn invalid_formatting_is_400_and_skips_sender() {
    let store = store().await;
    let stub = Arc::new(StubSender::ok("$created:localhost"));
    let app = app(store, stub.clone());
    let account_id = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account_id}/rooms/!r:localhost/send");

    // formatted_body without format → both must be present together.
    let (status, err) = send(
        &app,
        "POST",
        &uri,
        Some(json!({ "body": "hi", "formatted_body": "<b>hi</b>" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    // an unrecognized format value is rejected.
    let (status, err) = send(
        &app,
        "POST",
        &uri,
        Some(json!({
            "body": "hi",
            "format": "text/markdown",
            "formatted_body": "**hi**",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"]["code"], "bad_request");

    // Neither malformed request reached the sender.
    assert!(stub.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn stickers_validate_and_forward_metadata_and_relations() {
    let sender = Arc::new(StubSender::ok("$sticker"));
    let app = app(store().await, sender.clone());
    let account = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account}/rooms/!stickers:hs/send-sticker");
    for info in [
        json!({}),
        json!({"w":278,"h":185,"mimetype":"image/png","size":129986,"is_animated":false}),
    ] {
        let (status, body) = send(
            &app,
            "POST",
            &uri,
            Some(json!({"body":"Mnt","url":"mxc://hs/sticker","info":info,"thread_root":"$root"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["event_id"], "$sticker");
    }
    assert_eq!(sender.calls().len(), 2);
    let calls = sender.calls();
    let Call::Sticker {
        sticker,
        thread_root,
        ..
    } = &calls[1]
    else {
        panic!("sticker call expected")
    };
    assert_eq!(sticker.info["w"], 278);
    assert_eq!(thread_root.as_deref(), Some("$root"));
    for request in [
        json!({"body":" ","url":"mxc://hs/x"}),
        json!({"body":"x","url":"https://tracker.test/x"}),
        json!({"body":"x","url":"mxc://hs/x","info":{"w":0}}),
        json!({"body":"x","url":"mxc://hs/x","info":{"h":999999}}),
        json!({"body":"x","url":"mxc://hs/x","info":{"mimetype":"text/html"}}),
    ] {
        assert_eq!(
            send(&app, "POST", &uri, Some(request)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(sender.calls().len(), 2);
}

fn media_uri(account_id: Uuid, room: &str) -> String {
    format!("/v1/accounts/{account_id}/rooms/{room}/send-media")
}

/// ADR 0142 section 4: `info` and a client thumbnail reach the sender on the
/// attachment, the thumbnail is claimed after the original, and both are
/// consumed with the send; the `txn_id` is passed through.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_carries_info_and_a_thumbnail_and_consumes_both() {
    let sender = Arc::new(StubSender::ok("$video:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let (account_id, upload_id, thumb_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    uploads.set_kind(upload_id, axon_api::MediaUploadKindDto::Video);

    let (status, body) = send(
        &app,
        "POST",
        &media_uri(account_id, "!room:localhost"),
        Some(json!({
            "upload_id": upload_id,
            "info": {"width": 1920, "height": 1080, "duration_ms": 31250},
            "thumbnail_upload_id": thumb_id,
            "txn_id": "c0ffee",
        })),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["event_id"], "$video:localhost");
    assert_eq!(
        uploads.claims(),
        vec![(account_id, upload_id), (account_id, thumb_id)]
    );
    assert_eq!(
        uploads.completes(),
        vec![(account_id, upload_id), (account_id, thumb_id)]
    );
    assert!(uploads.releases().is_empty());
    let [Call::SendMedia { attachment, .. }] = &sender.calls()[..] else {
        panic!("one media send: {:?}", sender.calls());
    };
    assert_eq!(attachment.kind, MediaSendKind::Video);
    assert_eq!(
        (attachment.width, attachment.height, attachment.duration_ms),
        (Some(1920), Some(1080), Some(31250))
    );
    assert_eq!(attachment.thumbnail, Some(common::stub_thumbnail()));
    assert_eq!(sender.txn_ids(), vec![Some("c0ffee".to_owned())]);
}

struct ImageInspector(Option<axon_core::SendImageMetadata>);

#[async_trait::async_trait]
impl axon_api::SendThumbnailer for ImageInspector {
    async fn inspect(
        &self,
        _: Uuid,
        _: &str,
        _: Uuid,
        generate: bool,
    ) -> axon_core::SendImageMetadata {
        let mut result = axon_core::SendImageMetadata::default();
        if let Some(metadata) = &self.0 {
            result.dimensions = metadata.dimensions;
            if generate {
                result.thumbnail = metadata.thumbnail.clone();
            }
        }
        result
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn image_inspection_runs_on_both_send_paths_and_preserves_fallbacks() {
    let store = store().await;
    for (previews, supplied, readable) in [
        (false, false, true),
        (true, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        let sender = Arc::new(StubSender::ok("$image:localhost"));
        let uploads = Arc::new(StubUploads::ok());
        let mut generated = common::stub_thumbnail();
        generated.width += 1;
        let inspection = readable.then(|| axon_core::SendImageMetadata {
            dimensions: Some((1200, 900)),
            thumbnail: Some(generated.clone()),
        });
        let app = axon_api::router(
            state_with_uploads(store.clone(), sender.clone(), uploads.clone())
                .with_send_thumbnailer(Arc::new(ImageInspector(inspection))),
        );
        let account = Uuid::new_v4();
        let upload = Uuid::new_v4();
        let thumbnail = Uuid::new_v4();
        uploads.set_kind(upload, axon_api::MediaUploadKindDto::Image);
        let mut request = json!({"upload_id": upload, "info": {"width": 50, "height": 40}});
        if previews {
            request["url_previews"] = json!([]);
        }
        if supplied {
            request["thumbnail_upload_id"] = json!(thumbnail);
        }
        let (status, body) = send(
            &app,
            "POST",
            &format!("/v1/accounts/{account}/rooms/!room:localhost/send-media"),
            Some(request),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let calls = sender.calls();
        let attachment = match calls.as_slice() {
            [Call::SendMedia { attachment, .. }] => attachment,
            [Call::SendPreviews {
                attachment: Some(attachment),
                ..
            }] => attachment,
            _ => panic!("expected one media send: {calls:?}"),
        };
        let dimensions = if readable {
            (Some(1200), Some(900))
        } else {
            (Some(50), Some(40))
        };
        assert_eq!((attachment.width, attachment.height), dimensions);
        let expected = if supplied {
            Some(common::stub_thumbnail())
        } else {
            readable.then_some(generated)
        };
        assert_eq!(attachment.thumbnail, expected);
        assert!(uploads.releases().is_empty());
    }
}

/// A malformed `info`, `txn_id` or a thumbnail that is the original is a
/// `400` before anything is claimed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_rejects_malformed_fields_before_any_claim() {
    let sender = Arc::new(StubSender::ok("$unused"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    let upload_id = Uuid::new_v4();
    for extra in [
        json!({"info": {"width": 10}}),
        json!({"info": {"width": 0, "height": 10}}),
        json!({"info": {"duration_ms": 9007199254740992_u64}}),
        json!({"txn_id": ""}),
        json!({"txn_id": "has space"}),
        json!({"txn_id": "x".repeat(65)}),
        json!({"thumbnail_upload_id": upload_id}),
        json!({"thumbnail_upload_id": upload_id, "caption": "https://e.org",
               "url_previews": [{"matched_url": "https://e.org"}]}),
    ] {
        let mut body = json!({"upload_id": upload_id});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, _) = send(
            &app,
            "POST",
            &media_uri(account_id, "!r:localhost"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
    }
    assert!(uploads.claims().is_empty());
    assert!(sender.calls().is_empty());
}

/// A field or thumbnail the upload's kind cannot carry, or a thumbnail that
/// fails validation, is a `400` that releases everything claimed and sends
/// nothing (ADR 0142 section 4).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_kind_mismatch_or_invalid_thumbnail_releases_every_claim() {
    use axon_api::MediaUploadKindDto::{Audio, Image};
    let sender = Arc::new(StubSender::ok("$unused"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    for (kind, extra, thumbnail) in [
        (Audio, json!({"thumbnail_upload_id": Uuid::new_v4()}), None),
        (Audio, json!({"info": {"width": 2, "height": 2}}), None),
        (Image, json!({"info": {"duration_ms": 5}}), None),
        (
            Image,
            json!({"thumbnail_upload_id": Uuid::new_v4()}),
            Some(common::StubThumbnail::Invalid),
        ),
    ] {
        uploads.set_thumbnail(thumbnail.unwrap_or(common::StubThumbnail::Ready));
        let upload_id = Uuid::new_v4();
        uploads.set_kind(upload_id, kind);
        let mut body = json!({"upload_id": upload_id});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let (status, _) = send(
            &app,
            "POST",
            &media_uri(account_id, "!r:localhost"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind:?} {extra}");
    }
    let mut claims = uploads.claims();
    let mut releases = uploads.releases();
    claims.sort();
    releases.sort();
    assert_eq!(claims, releases, "everything claimed was released");
    assert_eq!(claims.len(), 5, "4 originals, 1 invalid thumbnail");
    assert!(uploads.completes().is_empty());
    assert!(sender.calls().is_empty());
}

/// A thumbnail the decoder could not finish in time is not the client's
/// fault: the media goes without it, and the thumbnail is still consumed
/// with the send. A failed send releases both.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_skipped_thumbnail_sends_without_it_and_failure_releases_both() {
    let sender = Arc::new(StubSender::ok("$img:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    uploads.set_thumbnail(common::StubThumbnail::Skipped);
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let (account_id, upload_id, thumb_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let body = json!({"upload_id": upload_id, "thumbnail_upload_id": thumb_id});
    let (status, _) = send(
        &app,
        "POST",
        &media_uri(account_id, "!r:localhost"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let [Call::SendMedia { attachment, .. }] = &sender.calls()[..] else {
        panic!();
    };
    assert_eq!(attachment.thumbnail, None);
    assert_eq!(
        uploads.completes(),
        vec![(account_id, upload_id), (account_id, thumb_id)]
    );

    let sender = Arc::new(StubSender::failing(Outcome::Upstream("hs".into())));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender, uploads.clone());
    let (status, _) = send(
        &app,
        "POST",
        &media_uri(account_id, "!r:localhost"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        uploads.releases(),
        vec![(account_id, upload_id), (account_id, thumb_id)]
    );
    assert!(uploads.completes().is_empty());
}

/// ADR 0142 section 4: a retry with the `txn_id` of a send that succeeded
/// gets its event id, sends nothing and deletes the retry's own staged
/// uploads. The same id in another room, or after a failed send, is a new
/// send.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_retry_with_a_sent_txn_id_returns_the_first_event() {
    let sender = Arc::new(StubSender::ok("$first:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    let request = |txn: &str| json!({"upload_id": Uuid::new_v4(), "thumbnail_upload_id": Uuid::new_v4(), "txn_id": txn});
    let (status, _) = send(
        &app,
        "POST",
        &media_uri(account_id, "!a:localhost"),
        Some(request("t1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(uploads.claims().len(), 2);

    let retry = request("t1");
    let (status, body) = send(
        &app,
        "POST",
        &media_uri(account_id, "!a:localhost"),
        Some(retry.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$first:localhost");
    assert_eq!(sender.calls().len(), 1, "the retry sent nothing");
    assert_eq!(uploads.claims().len(), 2, "and claimed nothing");
    let ids = |v: &Value, field: &str| {
        (
            account_id,
            v[field].as_str().unwrap().parse::<Uuid>().unwrap(),
        )
    };
    assert_eq!(
        uploads.deletes(),
        vec![ids(&retry, "upload_id"), ids(&retry, "thumbnail_upload_id")]
    );

    let (status, _) = send(
        &app,
        "POST",
        &media_uri(account_id, "!b:localhost"),
        Some(request("t1")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sender.calls().len(), 2, "another room is another send");

    let sender = Arc::new(StubSender::failing(Outcome::Upstream("hs".into())));
    let app = app_with_uploads(store().await, sender.clone(), Arc::new(StubUploads::ok()));
    let other = Uuid::new_v4();
    for _ in 0..2 {
        let (status, _) = send(
            &app,
            "POST",
            &media_uri(other, "!a:localhost"),
            Some(request("t2")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }
    assert_eq!(sender.txn_ids().len(), 2, "a failed send is not remembered");
}

/// A retry whose `txn_id` is still in flight waits for that send and gets
/// its event id, and a client that disconnects mid-send does not strand its
/// claims: the task settles them anyway (ADR 0142 section 4).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_retry_joins_an_in_flight_send_and_a_disconnect_still_settles() {
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let sender = Arc::new(StubSender::ok("$slow:localhost").with_preview_gate(gate.clone()));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    let first_upload = Uuid::new_v4();
    let uri = media_uri(account_id, "!a:localhost");

    let first = {
        let (app, uri) = (app.clone(), uri.clone());
        tokio::spawn(async move {
            send(
                &app,
                "POST",
                &uri,
                Some(json!({"upload_id": first_upload, "txn_id": "t"})),
            )
            .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), gate.0.notified())
        .await
        .expect("the first send reached the sender");
    // The client gives up: dropping the request must not cancel the send.
    first.abort();
    let retry = {
        let (app, uri) = (app.clone(), uri.clone());
        tokio::spawn(async move {
            send(
                &app,
                "POST",
                &uri,
                Some(json!({"upload_id": Uuid::new_v4(), "txn_id": "t"})),
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !retry.is_finished(),
        "the retry waits for the send in flight"
    );
    gate.1.notify_waiters();
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), retry)
        .await
        .expect("the retry is answered once the first send ends")
        .unwrap();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$slow:localhost");
    assert_eq!(sender.txn_ids(), vec![Some("t".to_owned())], "sent once");
    assert_eq!(
        uploads.completes(),
        vec![(account_id, first_upload)],
        "the abandoned request's upload was still consumed"
    );
}

/// The preview-aware path takes the same fields: the thumbnail rides on the
/// attachment and the `txn_id` reaches the sender.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_with_previews_takes_info_thumbnail_and_txn_id() {
    let sender = Arc::new(StubSender::ok("$p:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let (account_id, upload_id, thumb_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (status, body) = send(
        &app,
        "POST",
        &media_uri(account_id, "!r:localhost"),
        Some(json!({
            "upload_id": upload_id,
            "caption": "https://example.org",
            "url_previews": [{"matched_url": "https://example.org"}],
            "info": {"width": 4, "height": 3},
            "thumbnail_upload_id": thumb_id,
            "txn_id": "p1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let [Call::SendPreviews {
        attachment: Some(attachment),
        ..
    }] = &sender.calls()[..]
    else {
        panic!("{:?}", sender.calls());
    };
    assert_eq!((attachment.width, attachment.height), (Some(4), Some(3)));
    assert_eq!(attachment.thumbnail, Some(common::stub_thumbnail()));
    assert_eq!(sender.txn_ids(), vec![Some("p1".to_owned())]);
    assert_eq!(
        uploads.completes(),
        vec![(account_id, upload_id), (account_id, thumb_id)]
    );
}

/// The #1241 review: a `txn_id` reused for a different message is a `409`
/// that keeps the new message's uploads, and a retry never deletes an upload
/// the earlier send named itself.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_txn_id_reuse_is_409_and_a_retry_keeps_the_senders_uploads() {
    let sender = Arc::new(StubSender::ok("$first:localhost"));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender.clone(), uploads.clone());
    let account_id = Uuid::new_v4();
    let uri = media_uri(account_id, "!a:localhost");
    let upload_id = Uuid::new_v4();
    let first = json!({"upload_id": upload_id, "caption": "one", "txn_id": "r1"});
    assert_eq!(
        send(&app, "POST", &uri, Some(first.clone())).await.0,
        StatusCode::OK
    );

    // Same id, different caption: another message.
    let other = Uuid::new_v4();
    let (status, body) = send(
        &app,
        "POST",
        &uri,
        Some(json!({"upload_id": other, "caption": "two", "txn_id": "r1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        uploads.deletes().is_empty(),
        "the other message's upload is kept"
    );

    // The same request again, naming the first send's own upload: answered
    // from the map, and that upload is not the retry's to delete.
    let (status, body) = send(&app, "POST", &uri, Some(first)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["event_id"], "$first:localhost");
    assert!(uploads.deletes().is_empty(), "{:?}", uploads.deletes());
    assert_eq!(sender.calls().len(), 1);
}

/// The #1241 review, round 3: a send task that panics still releases what it
/// claimed, so a retry can claim the uploads again instead of finding them
/// stuck `sending` until the next boot.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn send_media_panic_still_releases_the_claims() {
    let sender = Arc::new(StubSender::failing(Outcome::Panic));
    let uploads = Arc::new(StubUploads::ok());
    let app = app_with_uploads(store().await, sender, uploads.clone());
    let (account_id, upload_id, thumb_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (status, _) = send(
        &app,
        "POST",
        &media_uri(account_id, "!r:localhost"),
        Some(json!({"upload_id": upload_id, "thumbnail_upload_id": thumb_id, "txn_id": "p"})),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    // Released from a task of its own once the panicking task unwinds.
    let expected = vec![(account_id, upload_id), (account_id, thumb_id)];
    for _ in 0..100 {
        if uploads.releases() == expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(uploads.releases(), expected);
    assert!(uploads.completes().is_empty());
}
