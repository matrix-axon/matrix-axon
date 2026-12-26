//! Handler tests for the outbound read-receipt and typing-notice routes
//! (ADR 0067, ADR 0068 M19a).
//!
//! Mirrors `tests/mutations.rs`: drives the real router with a
//! [`StubEphemeral`] in place of the SDK gateway, asserting routing, request
//! decoding, the success envelope, and `SendError` → HTTP-status mapping
//! without a homeserver.
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-api --test ephemeral -- --ignored
//! ```

mod common;

use std::sync::Arc;

use axon_api::{AppState, EphemeralSender};
use axon_store::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{
    EphemeralCall, EphemeralOutcome, StubDeviceList, StubEphemeral, StubLifecycle, StubMediaProxy,
    StubSender, StubTokenVerifier, StubTrust, StubVerification, TEST_TOKEN,
};
use serde_json::{json, Value};
use tower::ServiceExt; // for `oneshot`
use uuid::Uuid;

async fn store() -> Store {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
    Store::connect(&url, 5).await.expect("connect + migrate")
}

/// Build the router around a given ephemeral sender. The live bus, message
/// sender, and lifecycle port are unused here.
fn app(store: Store, ephemeral: Arc<dyn EphemeralSender>) -> axum::Router {
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    let sender = Arc::new(StubSender::ok("$unused:localhost"));
    let lifecycle = Arc::new(StubLifecycle::ok(Uuid::nil()));
    let verify = Arc::new(StubVerification::ok("$unused-flow"));
    let trust = Arc::new(StubTrust::ok());
    let devices = Arc::new(StubDeviceList::ok());
    let verifier = Arc::new(StubTokenVerifier::ok());
    let media = Arc::new(StubMediaProxy);
    axon_api::router(
        AppState::new(
            store, live, sender, lifecycle, verify, trust, devices, verifier, media, None,
        )
        .with_ephemeral(ephemeral),
    )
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
async fn read_receipt_routes_to_sender_and_envelope_result() {
    let store = store().await;
    let stub = Arc::new(StubEphemeral::ok());
    let app = app(store, stub.clone());

    let account_id = Uuid::new_v4();
    let room_id = "!room:localhost";
    let event_id = "$target:localhost";

    let (status, body) = send(
        &app,
        "POST",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/read"),
        Some(json!({ "event_id": event_id })),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({}));
    assert_eq!(
        stub.calls(),
        vec![EphemeralCall::ReadReceipt {
            account_id,
            room_id: room_id.to_owned(),
            event_id: event_id.to_owned(),
        }]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn marking_rooms_read_answers_each_room_once_in_order() {
    let store = store().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    // One room under two accounts, and a repeat.
    let request = json!({ "rooms": [
        { "account_id": first, "room_id": "!a:localhost" },
        { "account_id": second, "room_id": "!a:localhost" },
        { "account_id": first, "room_id": "!a:localhost" },
    ] });

    let stub = Arc::new(StubEphemeral::ok());
    let ok = app(store.clone(), stub.clone());
    let (status, body) = send(&ok, "POST", "/v1/rooms/read", Some(request.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["data"],
        json!([
            { "account_id": first, "room_id": "!a:localhost", "event_id": "$newest" },
            { "account_id": second, "room_id": "!a:localhost", "event_id": "$newest" },
        ])
    );
    let mark = |account_id| EphemeralCall::MarkRead {
        account_id,
        room_id: "!a:localhost".to_owned(),
    };
    assert_eq!(stub.calls(), vec![mark(first), mark(second)]);

    // A room that fails is that room's result, not the request's.
    let refusing = StubEphemeral::failing(EphemeralOutcome::Upstream("no".into()));
    let failing = app(store, Arc::new(refusing));
    let (status, body) = send(&failing, "POST", "/v1/rooms/read", Some(request)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"][1]["error"]["code"], "bad_gateway");
    assert_eq!(body["data"][1].get("event_id"), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn marking_too_many_rooms_read_sends_nothing() {
    let stub = Arc::new(StubEphemeral::ok());
    let app = app(store().await, stub.clone());
    // Repeats count toward the cap.
    let room = json!({ "account_id": Uuid::new_v4(), "room_id": "!a:localhost" });
    let request = json!({ "rooms": vec![room; 101] });
    let (status, body) = send(&app, "POST", "/v1/rooms/read", Some(request)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "bad_request");
    assert_eq!(stub.calls(), vec![]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn typing_notice_routes_to_sender_and_envelope_result() {
    let store = store().await;
    let stub = Arc::new(StubEphemeral::ok());
    let app = app(store, stub.clone());

    let account_id = Uuid::new_v4();
    let room_id = "!room:localhost";

    let (status, body) = send(
        &app,
        "PUT",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/typing"),
        Some(json!({ "typing": true })),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"], json!({}));

    let (status, _) = send(
        &app,
        "PUT",
        &format!("/v1/accounts/{account_id}/rooms/{room_id}/typing"),
        Some(json!({ "typing": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(
        stub.calls(),
        vec![
            EphemeralCall::Typing {
                account_id,
                room_id: room_id.to_owned(),
                typing: true,
            },
            EphemeralCall::Typing {
                account_id,
                room_id: room_id.to_owned(),
                typing: false,
            },
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ephemeral_error_maps_to_status() {
    let store = store().await;
    let account_id = Uuid::new_v4();
    let uri = format!("/v1/accounts/{account_id}/rooms/!r:localhost/read");

    let cases = [
        (
            EphemeralOutcome::NotFound("x".into()),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            EphemeralOutcome::Forbidden("x".into()),
            StatusCode::FORBIDDEN,
            "forbidden",
        ),
        (
            EphemeralOutcome::Unavailable("x".into()),
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        ),
        (
            EphemeralOutcome::Invalid("x".into()),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            EphemeralOutcome::Upstream("x".into()),
            StatusCode::BAD_GATEWAY,
            "bad_gateway",
        ),
    ];

    for (outcome, want_status, want_code) in cases {
        let app = app(store.clone(), Arc::new(StubEphemeral::failing(outcome)));
        let (status, body) = send(
            &app,
            "POST",
            &uri,
            Some(json!({ "event_id": "$e:localhost" })),
        )
        .await;
        assert_eq!(status, want_status);
        assert_eq!(body["error"]["code"], want_code);
    }
}
