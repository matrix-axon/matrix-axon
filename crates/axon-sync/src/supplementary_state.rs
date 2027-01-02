//! Isolated state-only Sliding Sync transport for state the primary
//! `SyncService` does not request for the full room list: room image packs and
//! their hierarchy (ADR 0124), guest access and server ACL (ADR 0126), and
//! pinned messages (ADR 0084).
//!
//! Never submit these responses to SDK sync processing: a second SDK connection
//! can otherwise overwrite room summaries and pagination owned by SyncService.

use std::sync::Arc;
use std::time::Duration;

use matrix_sdk::ruma::api::client::sync::sync_events::msc4186::{self, request};
use matrix_sdk::ruma::events::{AnySyncStateEvent, StateEventType};
use matrix_sdk::{config::RequestConfig, Client};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::engine::{persist_room_state_value, PersistContext};
use crate::homeserver_gate::{outcome_of, HomeserverGate};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

// Parent claims and their reciprocal/permission evidence must hydrate on cold
// start as well as update live. Do not request all room members: unverifiable
// non-reciprocal claims are conservatively omitted by discovery. Guest access
// and server ACL are `/metadata` snapshots the primary sync never requests;
// what this delivers is positive evidence only, never proof of absence.
const REQUIRED_STATE: &[(&str, &str)] = &[
    (axon_core::image_pack::ROOM_PACK_TYPES[0], "*"),
    (axon_core::image_pack::ROOM_PACK_TYPES[1], "*"),
    ("m.space.parent", "*"),
    ("m.space.child", "*"),
    ("m.room.create", ""),
    ("m.room.power_levels", ""),
    ("m.room.member", "$ME"),
    ("m.room.guest_access", ""),
    ("m.room.server_acl", ""),
    // The SDK only requests current pins on explicit room subscriptions.
    ("m.room.pinned_events", ""),
];

/// The connection and list names. The position lives in memory only, so a
/// rename costs one fresh connection, as every restart already does.
const CONN_ID: &str = "axon-state";
const LIST: &str = "state";

fn allowed_state(kind: &str, key: &str, local_user: &str) -> bool {
    REQUIRED_STATE.iter().any(|(allowed, state_key)| {
        kind == *allowed
            && (*state_key == "*"
                || key == *state_key
                || (*state_key == "$ME" && key == local_user))
    })
}

fn decode_state_event(raw: &str) -> serde_json::Result<(AnySyncStateEvent, serde_json::Value)> {
    let mut value: serde_json::Value = serde_json::from_str(raw)?;
    let event = match serde_json::from_str(raw) {
        Ok(event) => event,
        // The SDK has no pack without `images`, and none with a malformed one.
        // This connection is the only one to deliver a cleared pack, and readers
        // judge the content themselves, so keep it as it is.
        Err(_)
            if value["type"]
                .as_str()
                .is_some_and(axon_core::image_pack::is_room_pack_type)
                && value["content"].is_object() =>
        {
            let mut for_decode = value.clone();
            for_decode["content"] = serde_json::json!({ "images": {} });
            serde_json::from_value(for_decode)?
        }
        Err(error) => {
            if !matches!(
                value.get("type").and_then(serde_json::Value::as_str),
                Some("m.space.parent" | "m.space.child")
            ) {
                return Err(error);
            }
            let Some(content) = value
                .get_mut("content")
                .and_then(serde_json::Value::as_object_mut)
            else {
                return Err(error);
            };
            // An omitted or invalid via clears the current relationship.
            // Keep the event identity and project missing routing information
            // for invalid via, including arrays containing invalid server names.
            if content.get("via").is_some_and(|via| {
                serde_json::from_value::<Vec<matrix_sdk::ruma::OwnedServerName>>(via.clone())
                    .is_ok()
            }) {
                return Err(error);
            }
            content.remove("via");
            let mut for_decode = value.clone();
            for_decode["content"]["via"] = serde_json::json!([]);
            serde_json::from_value(for_decode)?
        }
    };
    Ok((event, value))
}

fn request(pos: Option<String>, range_end: u32) -> msc4186::Request {
    let mut request = msc4186::Request::new();
    request.conn_id = Some(CONN_ID.into());
    request.pos = pos;
    request.timeout = Some(Duration::from_secs(30));
    let mut list = request::List::default();
    list.ranges = vec![(0u32.into(), range_end.into())];
    list.room_details.timeline_limit = 0u32.into();
    list.room_details.required_state = REQUIRED_STATE
        .iter()
        .map(|(kind, key)| (StateEventType::from(*kind), (*key).to_owned()))
        .collect();
    let mut filters = request::ListFilters::default();
    filters.is_invite = Some(false);
    list.filters = Some(filters);
    request.lists.insert(LIST.into(), list);
    request
}

async fn poll(
    client: &Client,
    request: msc4186::Request,
) -> Result<msc4186::Response, matrix_sdk::HttpError> {
    client
        .send(request)
        .with_request_config(
            RequestConfig::new()
                .disable_retry()
                .timeout(REQUEST_TIMEOUT),
        )
        .await
}

/// One worker per account run, canceled and joined before restart.
/// Only allowlisted required_state is projected; all summaries, timelines,
/// account data and extensions in this transport's responses are ignored.
pub(crate) async fn run(
    client: Client,
    ctx: PersistContext,
    gate: Arc<HomeserverGate>,
    cancel: CancellationToken,
) {
    let account_id = ctx.account_id;
    transport(client.clone(), account_id, gate, cancel, |response| {
        let ctx = ctx.clone();
        let client = client.clone();
        async move {
            for (room_id, room) in response.rooms {
                let mut projection_attempts = 0;
                let mut malformed_events = 0;
                let mut ignored_events = 0;
                let mut guest_access_events = 0;
                let mut server_acl_events = 0;
                for raw in room.required_state {
                    let Ok((event, value)) = decode_state_event(raw.json().get()) else {
                        malformed_events += 1;
                        continue;
                    };
                    let kind = value.get("type").and_then(serde_json::Value::as_str);
                    if !kind.is_some_and(|kind| {
                        allowed_state(
                            kind,
                            value
                                .get("state_key")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or(""),
                            ctx.local_user_id.as_ref(),
                        )
                    }) {
                        ignored_events += 1;
                        continue;
                    }
                    match kind {
                        Some("m.room.guest_access") => guest_access_events += 1,
                        Some("m.room.server_acl") => server_acl_events += 1,
                        _ => {}
                    }
                    projection_attempts += 1;
                    persist_room_state_value(event, &value, &room_id, &client, &ctx).await;
                }
                if projection_attempts + malformed_events + ignored_events > 0 {
                    tracing::debug!(%account_id, %room_id, projection_attempts, malformed_events,
                        ignored_events, guest_access_events, server_acl_events,
                        "processed supplementary state batch");
                }
            }
        }
    })
    .await;
    tracing::debug!(%account_id, "supplementary state sync stopped");
}

/// Polls are long-polls to the homeserver gate (ADR 0122): each waits while the
/// gate's breaker is not closed and holds no slot, since it is meant to sit at
/// the homeserver for its server-side timeout. Hard failures still feed the
/// gate, and an outer timeout leaves a held slot for the abandoned poll.
async fn transport<F, Fut>(
    client: Client,
    account_id: Uuid,
    gate: Arc<HomeserverGate>,
    cancel: CancellationToken,
    mut consume: F,
) where
    F: FnMut(msc4186::Response) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    tracing::debug!(%account_id, "supplementary state sync started");
    let mut pos = None;
    let mut range_end = 99u32;
    let mut backoff = Duration::from_secs(2);
    loop {
        let clearance = tokio::select! {
            _ = cancel.cancelled() => return,
            clearance = gate.long_poll() => clearance,
        };
        let started = std::time::Instant::now();
        let initial = pos.is_none();
        let result = tokio::select! {
            _ = cancel.cancelled() => return,
            result = tokio::time::timeout(REQUEST_TIMEOUT, poll(&client, request(pos.clone(), range_end))) => result,
        };
        clearance.finish(outcome_of(&result));
        let delay = match result {
            Ok(Ok(response)) => {
                let request_elapsed_ms = started.elapsed().as_millis() as u64;
                let room_count = response.rooms.len();
                let state_event_count: usize = response
                    .rooms
                    .values()
                    .map(|room| room.required_state.len())
                    .sum();
                let previous_range_end = range_end;
                let listed_room_count = response.lists.get(LIST).map(|list| u64::from(list.count));
                pos = Some(response.pos.clone());
                if let Some(list) = response.lists.get(LIST) {
                    let count = u64::from(list.count).min(u64::from(u32::MAX)) as u32;
                    range_end = range_end.saturating_add(100).min(count.saturating_sub(1));
                }
                let consume_started = std::time::Instant::now();
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = consume(response) => {},
                }
                let recovered = backoff > Duration::from_secs(2);
                if initial || recovered || state_event_count > 0 || range_end != previous_range_end
                {
                    tracing::debug!(%account_id, initial, recovered, room_count, state_event_count,
                        listed_room_count, requested_range_end = previous_range_end, next_range_end = range_end,
                        request_elapsed_ms, processing_elapsed_ms = consume_started.elapsed().as_millis() as u64,
                        "supplementary state sync progressed");
                }
                backoff = Duration::from_secs(2);
                // A server returning immediately cannot create a busy poll loop.
                Duration::from_secs(1)
            }
            failure => {
                let position_reset = matches!(&failure, Ok(Err(error)) if error.client_api_error_kind() == Some(&matrix_sdk::ruma::api::error::ErrorKind::UnknownPos));
                let http_status = match &failure {
                    Ok(Err(error)) => error
                        .as_client_api_error()
                        .map(|error| error.status_code.as_u16()),
                    _ => None,
                };
                let failure_kind = match &failure {
                    Err(_) => "outer_timeout",
                    Ok(Err(_)) if position_reset => "unknown_position",
                    _ => "request_error",
                };
                if position_reset {
                    pos = None;
                    range_end = 99;
                }
                // Keep the position through transient failures. Restarting a
                // connection on every timeout would repeatedly rehydrate rooms.
                tracing::warn!(%account_id, failure_kind, http_status, position_reset,
                    request_elapsed_ms = started.elapsed().as_millis() as u64,
                    retry_secs = backoff.as_secs(), "supplementary state sync interrupted; retrying");
                let delay = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(60));
                delay
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Request, response::IntoResponse, Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{SessionMeta, SessionTokens};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    async fn client(address: std::net::SocketAddr) -> Client {
        let client = Client::builder()
            .homeserver_url(format!("http://{address}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SessionMeta {
                        user_id: "@packs:localhost".parse().unwrap(),
                        device_id: "PACKTEST".into(),
                    },
                    tokens: SessionTokens {
                        access_token: "fixture-token".into(),
                        refresh_token: None,
                    },
                },
                RoomLoadSettings::default(),
            )
            .await
            .unwrap();
        client
    }

    fn persist_context(
        client: &Client,
        store: axon_store::Store,
        account: &axon_store::Account,
    ) -> PersistContext {
        let (state_redaction_tx, _) = tokio::sync::mpsc::channel(32);
        let (live_tx, _) = tokio::sync::broadcast::channel(8);
        let room_details =
            crate::room_details::RoomDetailsChanges::new(account.account_id, live_tx.clone());
        PersistContext {
            ingestion: crate::client::IngestionClient::sdk_only(client, account.account_id),
            store,
            account_id: account.account_id,
            live_tx,
            index: None,
            local_user_id: Arc::from(account.user_id.as_str()),
            purge_on_leave: false,
            state_redaction_tx,
            room_details,
            gaps: None,
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn preexisting_pins_hydrate_and_an_empty_update_clears_them() {
        use axon_core::{LiveFrame, RoomDetailSource};
        use axon_store::{NewEvent, Store};

        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let account = store
            .upsert_account(
                &format!("@pins-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        let room_id = "!pins:localhost";
        let message_id = "$message:localhost";
        let pin_id = "$pin:localhost";
        let clear_id = "$clear:localhost";
        let message = json!({"type":"m.room.message","sender":account.user_id,
            "event_id":message_id,"origin_server_ts":1,"content":{"msgtype":"m.text","body":"Pinned"}});
        let pin = json!({"type":"m.room.pinned_events","state_key":"","sender":account.user_id,
            "event_id":pin_id,"origin_server_ts":2,"content":{"pinned":[message_id]}});
        let clear = json!({"type":"m.room.pinned_events","state_key":"","sender":account.user_id,
            "event_id":clear_id,"origin_server_ts":3,"content":{"pinned":[]}});

        // Reproduce a room whose history was already backfilled, leaving both
        // events in the archive and no current pin state for the read endpoint.
        for raw in [&message, &pin] {
            store
                .upsert_event(&NewEvent {
                    event_id: raw["event_id"].as_str().unwrap(),
                    account_id: account.account_id,
                    room_id,
                    sender: &account.user_id,
                    origin_ts: raw["origin_server_ts"].as_i64().unwrap(),
                    event_type: raw["type"].as_str().unwrap(),
                    content: Some(raw["content"].clone()),
                    raw_event: raw.clone(),
                    megolm_session_id: None,
                    redacts: None,
                    relates_to: None,
                    decrypted_body_text: None,
                })
                .await
                .unwrap();
        }
        let pinned = || store.pinned_events(account.account_id, room_id);
        assert!(pinned().await.unwrap().is_empty());

        let unpin = Arc::new(AtomicBool::new(false));
        let app = Router::new().fallback({
            let unpin = unpin.clone();
            move |request: Request| {
                let state = if unpin.load(Ordering::SeqCst) {
                    clear.clone()
                } else {
                    pin.clone()
                };
                async move {
                    if !request.uri().path().ends_with("/sync") {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    }
                    let body = axum::body::to_bytes(request.into_body(), 8192)
                        .await
                        .unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let required_state =
                        body["lists"]["state"]["required_state"].as_array().unwrap();
                    let state = if required_state.contains(&json!(["m.room.pinned_events", ""])) {
                        vec![state]
                    } else {
                        vec![]
                    };
                    Json(json!({"pos":"1","lists":{"state":{"count":1}},
                        "rooms":{(room_id):{"required_state": state}}}))
                    .into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cancel = CancellationToken::new();
        let client = client(address).await;
        let ctx = persist_context(&client, store.clone(), &account);
        let mut frames = ctx.live_tx.subscribe();
        let flusher = tokio::spawn(crate::room_details::run(
            ctx.room_details.clone(),
            cancel.clone(),
        ));
        let worker = tokio::spawn(run(client, ctx, HomeserverGate::for_test(), cancel.clone()));
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            // Polls can replay the same pin tuple before we request the unpin.
            // Identical writes must not enqueue a duplicate frame between
            // the initial pin and the unpin.
            for expected_pinned in [&[message_id][..], &[]] {
                let LiveFrame::RoomDetailsChanged(frame) = frames.recv().await.unwrap() else {
                    panic!("expected a room-details change");
                };
                assert_eq!(frame.account_id, account.account_id);
                assert_eq!(frame.room_id, room_id);
                assert_eq!(frame.sources, [RoomDetailSource::Pinned].into());
                let events = pinned().await.unwrap();
                let pinned_ids: Vec<_> =
                    events.iter().map(|event| event.event_id.as_str()).collect();
                assert_eq!(pinned_ids, expected_pinned);
                unpin.store(true, Ordering::SeqCst);
            }
        })
        .await;
        cancel.cancel();
        worker.await.unwrap();
        flusher.await.unwrap();
        server.abort();
        store.delete_account_row(account.account_id).await.unwrap();
        result.expect(
            "supplementary sync commits and announces the current pin and subsequent unpin",
        );
    }

    /// A cleared pack, and one with an image the SDK cannot read, arrive as they
    /// are. Dropping them would leave the pack before them in place.
    #[test]
    fn packs_the_sdk_rejects_keep_their_raw_content_and_identity() {
        for kind in axon_core::image_pack::ROOM_PACK_TYPES {
            for content in [
                json!({}),
                json!({"images":{"bad":{"url":3},"good":{"url":"mxc://localhost/good"}}}),
                json!({"images":3}),
            ] {
                let raw = json!({"type":kind,"state_key":"k","sender":"@a:localhost",
                    "event_id":"$pack:localhost","origin_server_ts":7,"content":content});
                let (event, value) = decode_state_event(&raw.to_string()).unwrap();
                assert_eq!(event.event_id(), "$pack:localhost");
                assert_eq!(value, raw);
            }
        }
        let raw = json!({"type":"m.room.image_pack","state_key":"k","sender":"@a:localhost",
            "event_id":"$pack:localhost","origin_server_ts":7,"content":3});
        assert!(decode_state_event(&raw.to_string()).is_err());
    }

    #[test]
    fn empty_space_relationship_clears_preserve_raw_content_and_identity() {
        for kind in ["m.space.parent", "m.space.child"] {
            let value = json!({"type":kind,"state_key":"!parent:localhost",
                "sender":"@packs:localhost","event_id":"$clear","origin_server_ts":42,
                "content":{}});
            let (event, raw) = decode_state_event(&value.to_string())
                .expect("a cleared relationship is valid state");
            assert_eq!(raw, value);
            assert_eq!(event.event_id().as_str(), "$clear");
            assert_eq!(u64::from(event.origin_server_ts().0), 42);
            assert!(!event.is_redacted());
        }
    }

    #[test]
    fn relationship_clear_decoding_preserves_redaction_and_rejects_other_malformed_state() {
        let mut value = json!({"type":"m.space.parent","state_key":"!parent:localhost",
            "sender":"@packs:localhost","event_id":"$clear","origin_server_ts":42,
            "content":{},"unsigned":{"redacted_because":{"event_id":"$redaction"}}});
        let (event, raw) = decode_state_event(&value.to_string()).unwrap();
        assert!(event.is_redacted());
        assert_eq!(raw, value);
        assert!(matches!(
            crate::engine::state_redaction_evidence(&event, &raw),
            axon_store::RoomStateRedaction::Redacted {
                event_id: Some("$redaction")
            }
        ));
        value.as_object_mut().unwrap().remove("unsigned");
        for invalid in [json!("invalid"), json!([true]), json!(["invalid server"])] {
            value["content"] = json!({"via":invalid});
            let (event, projected) = decode_state_event(&value.to_string()).unwrap();
            assert_eq!(event.event_id().as_str(), "$clear");
            assert_eq!(projected["content"], json!({}));
        }
        value["type"] = json!("m.room.name");
        value["state_key"] = json!("");
        value["content"] = json!({});
        assert!(decode_state_event(&value.to_string()).is_err());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn relationship_clears_replace_cached_links_through_pack_sync() {
        use axon_store::{RoomStateUpsert, Store};
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let account = store
            .upsert_account(
                &format!("@space-clears-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        for kind in ["m.space.parent", "m.space.child"] {
            store
                .upsert_room_state(&RoomStateUpsert {
                    account_id: account.account_id,
                    room_id: "!pack:localhost",
                    event_type: kind,
                    state_key: "!parent:localhost",
                    event_id: "$old",
                    sender: &account.user_id,
                    origin_ts: 1,
                    content: Some(json!({"via":["localhost"],"canonical":true})),
                })
                .await
                .unwrap();
        }
        let sender = account.user_id.clone();
        let app = Router::new().fallback(move || {
            let sender = sender.clone();
            async move {
                Json(json!({"pos":"1","lists":{"state":{"count":1}},
                "rooms":{"!pack:localhost":{"required_state":[
                    {"type":"m.space.parent","state_key":"!parent:localhost","sender":sender,
                        "event_id":"$clear-parent","origin_server_ts":2,"content":{}},
                    {"type":"m.space.child","state_key":"!parent:localhost","sender":sender,
                        "event_id":"$clear-child","origin_server_ts":2,"content":{"via":["invalid server"]}}
                ]}}}))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = client(address).await;
        let ctx = persist_context(&client, store.clone(), &account);
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(run(
            client.clone(),
            ctx,
            HomeserverGate::for_test(),
            cancel.clone(),
        ));
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut cleared = true;
                for kind in ["m.space.parent", "m.space.child"] {
                    let row = store
                        .room_state(
                            account.account_id,
                            "!pack:localhost",
                            kind,
                            "!parent:localhost",
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    cleared &= row.content == Some(json!({}));
                }
                if cleared {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        cancel.cancel();
        worker.await.unwrap();
        server.abort();
        assert!(
            result.is_ok(),
            "space relationship clears must replace cached links"
        );
        assert!(client
            .get_room(matrix_sdk::ruma::room_id!("!pack:localhost"))
            .is_none());
        store.delete_account_row(account.account_id).await.unwrap();
    }

    /// Guest access and server ACL reach `room_state` through this connection
    /// and announce one `metadata` change for the room; the same state
    /// delivered again announces nothing (ADR 0126).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn guest_access_and_server_acl_are_stored_and_announced_once() {
        use axon_core::RoomDetailSource;
        use axon_store::Store;
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let account = store
            .upsert_account(
                &format!("@details-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let sender = account.user_id.clone();
        let app = Router::new().fallback({
            let polls = polls.clone();
            move |uri: axum::http::Uri| {
                let sender = sender.clone();
                if uri.path().ends_with("/sync") {
                    polls.fetch_add(1, Ordering::SeqCst);
                }
                async move {
                    Json(json!({"pos":"1","lists":{"state":{"count":1}},
                    "rooms":{"!details:localhost":{"required_state":[
                        {"type":"m.room.guest_access","state_key":"","sender":sender,
                            "event_id":"$guest","origin_server_ts":2,
                            "content":{"guest_access":"can_join"}},
                        {"type":"m.room.server_acl","state_key":"","sender":sender,
                            "event_id":"$acl","origin_server_ts":2,
                            "content":{"allow":["*"],"deny":["evil.example"],
                                "allow_ip_literals":false}}
                    ]}}}))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = client(address).await;
        let ctx = persist_context(&client, store.clone(), &account);
        let room_details = ctx.room_details.clone();
        let cancel = CancellationToken::new();
        let worker = tokio::spawn(run(client, ctx, HomeserverGate::for_test(), cancel.clone()));
        let stored = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let rows = store
                    .room_metadata_states(
                        account.account_id,
                        "!details:localhost",
                        &["m.room.guest_access", "m.room.server_acl"],
                    )
                    .await
                    .unwrap();
                if rows.len() == 2 {
                    break rows;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("both types reach room_state");
        assert_eq!(
            stored
                .iter()
                .map(|row| row.state.event_id.as_str())
                .collect::<Vec<_>>(),
            ["$guest", "$acl"]
        );
        let first = room_details.take_pending();
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            first["!details:localhost"]
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [RoomDetailSource::Metadata]
        );
        // Let the next poll deliver the same state again.
        let after = polls.load(Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while polls.load(Ordering::SeqCst) < after + 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the transport keeps polling");
        assert!(
            room_details.take_pending().is_empty(),
            "an identical delivery is not a change"
        );
        cancel.cancel();
        worker.await.unwrap();
        server.abort();
        store.delete_account_row(account.account_id).await.unwrap();
    }

    #[test]
    fn hierarchy_state_allowlist_is_scoped() {
        for (kind, key) in REQUIRED_STATE {
            assert!(allowed_state(
                kind,
                if *key == "$ME" {
                    "@me:example.org"
                } else {
                    key
                },
                "@me:example.org"
            ));
        }
        assert!(allowed_state(
            "m.space.parent",
            "!parent:example.org",
            "@me:example.org"
        ));
        assert!(!allowed_state(
            "m.room.member",
            "@other:example.org",
            "@me:example.org"
        ));
        assert!(!allowed_state(
            "m.room.power_levels",
            "unexpected",
            "@me:example.org"
        ));
        assert!(!allowed_state("m.room.name", "", "@me:example.org"));
    }

    #[tokio::test]
    async fn state_only_sync_requests_both_types_and_delivers_pack_updates() {
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let count = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback({
            let requests = requests.clone();
            move |request: Request| {
                let requests = requests.clone();
                let count = count.clone();
                async move {
                    if !request.uri().path().ends_with("/sync") {
                        return (axum::http::StatusCode::NOT_FOUND, Json(json!({}))).into_response();
                    }
                    let body = axum::body::to_bytes(request.into_body(), 8192).await.unwrap();
                    requests.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let kind = if n == 0 { "im.ponies.room_emotes" } else { "m.room.image_pack" };
                    Json(json!({"pos": (n+1).to_string(), "lists": {"state": {"count": 1, "ops": [{"op":"SYNC", "range":[0,0], "room_ids":["!pack:localhost"]}]}},
                        "rooms": {"!pack:localhost": {"initial": n == 0, "name": "must not overwrite", "prev_batch": "foreign-page", "required_state": [{
                            "type": kind, "state_key": "custom", "event_id": format!("$pack{n}"),
                            "sender": "@packs:localhost", "origin_server_ts": n+1,
                            "content": {"images": if n == 0 { json!({"allthethings": {"url": "mxc://example.org/x"}}) } else { json!({}) }}
                        }]}}
                    })).into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = client(address).await;
        let mut events = Vec::<Value>::new();
        let mut pos = None;
        for _ in 0..2 {
            let response =
                tokio::time::timeout(Duration::from_secs(5), poll(&client, request(pos, 99)))
                    .await
                    .unwrap()
                    .unwrap();
            pos = Some(response.pos.clone());
            for room in response.rooms.into_values() {
                events.extend(
                    room.required_state
                        .into_iter()
                        .map(|raw| serde_json::from_str(raw.json().get()).unwrap()),
                );
            }
        }
        // Even a response with room metadata must not enter SDK room processing.
        assert!(client
            .get_room(matrix_sdk::ruma::room_id!("!pack:localhost"))
            .is_none());
        let requests = requests.lock().unwrap();
        let list = &requests[0]["lists"]["state"];
        assert_eq!(requests[0]["conn_id"], "axon-state");
        assert_eq!(list["timeline_limit"], 0);
        assert_eq!(list["filters"]["is_invite"], false);
        assert_eq!(
            list["required_state"],
            json!([
                ["m.room.image_pack", "*"],
                ["im.ponies.room_emotes", "*"],
                ["m.space.parent", "*"],
                ["m.space.child", "*"],
                ["m.room.create", ""],
                ["m.room.power_levels", ""],
                ["m.room.member", "$ME"],
                ["m.room.guest_access", ""],
                ["m.room.server_acl", ""],
                ["m.room.pinned_events", ""]
            ])
        );
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0]["content"]["images"]["allthethings"]["url"],
            "mxc://example.org/x"
        );
        assert_eq!(events[1]["content"]["images"], json!({}));
        server.abort();
    }

    #[tokio::test]
    async fn pack_poll_preserves_primary_room_metadata_and_pagination() {
        let app = Router::new().fallback(|request: Request| async move {
            let body = axum::body::to_bytes(request.into_body(), 8192)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            let primary = body["conn_id"] == "primary";
            let name = if primary { "Primary" } else { "Foreign" };
            let list = if primary { "main" } else { "state" };
            Json(json!({"pos":"1", "lists": {list: {"count":1}},
                "rooms":{"!pack:localhost":{
                    "initial":true,"name":name,"prev_batch":name,
                    "bump_stamp": if primary { 100 } else { 900 },
                    "required_state":[{"type":"m.room.name","state_key":"",
                        "sender":"@packs:localhost","event_id":format!("${name}"),
                        "origin_server_ts":1,"content":{"name":name}}]
                }}
            }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = client(address).await;
        let primary = client
            .sliding_sync("primary")
            .unwrap()
            .add_list(
                matrix_sdk::SlidingSyncList::builder("main")
                    .sync_mode(matrix_sdk::SlidingSyncMode::new_growing(100)),
            )
            .build()
            .await
            .unwrap();
        primary.sync_once().await.unwrap();
        let room = client
            .get_room(matrix_sdk::ruma::room_id!("!pack:localhost"))
            .unwrap();
        assert_eq!(room.name().as_deref(), Some("Primary"));
        assert_eq!(room.last_prev_batch().as_deref(), Some("Primary"));
        let recency = room.recency_stamp();
        poll(&client, request(None, 99)).await.unwrap();
        assert_eq!(room.name().as_deref(), Some("Primary"));
        assert_eq!(room.last_prev_batch().as_deref(), Some("Primary"));
        assert_eq!(room.recency_stamp(), recency);
        server.abort();
    }

    /// A breaker opened by any caller's failures stops the pack poll too (ADR
    /// 0122): nothing reaches the homeserver while it is open.
    #[tokio::test]
    async fn no_poll_is_sent_while_the_gate_breaker_is_open() {
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback({
            let hits = hits.clone();
            // `restore_session` makes requests of its own; count only polls.
            move |uri: axum::http::Uri| {
                if uri.path().ends_with("/sync") {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                async { Json(json!({ "pos": "1" })) }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let gate = HomeserverGate::for_test();
        gate.open_for_test();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(transport(
            client(address).await,
            Uuid::new_v4(),
            Arc::clone(&gate),
            cancel.clone(),
            |_| async {},
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "a poll went out past an open breaker"
        );
        assert_eq!(gate.snapshot().waiting, 1, "the poll waits at the gate");
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }

    /// A poll abandoned at the outer timeout may still be running at the
    /// homeserver, so it leaves a held slot and halves the limit (ADR 0122).
    #[tokio::test(start_paused = true)]
    async fn a_timed_out_poll_holds_a_gate_slot() {
        let app = Router::new().fallback(|| async {
            std::future::pending::<()>().await;
            Json(json!({}))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let gate = HomeserverGate::for_test();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(transport(
            client(address).await,
            Uuid::new_v4(),
            Arc::clone(&gate),
            cancel.clone(),
            |_| async {},
        ));
        let mut snapshot = gate.snapshot();
        for _ in 0..(REQUEST_TIMEOUT.as_secs() * 2) {
            if snapshot.held > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            snapshot = gate.snapshot();
        }
        assert_eq!((snapshot.held, snapshot.limit), (1, 1), "{snapshot:?}");
        cancel.cancel();
        task.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn worker_cancels_a_hung_request() {
        let seen = Arc::new(tokio::sync::Notify::new());
        let app = Router::new().fallback({
            let seen = seen.clone();
            move || {
                let seen = seen.clone();
                async move {
                    seen.notify_one();
                    std::future::pending::<()>().await;
                    Json(json!({}))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cancel = CancellationToken::new();
        let task = tokio::spawn(transport(
            client(address).await,
            Uuid::new_v4(),
            HomeserverGate::for_test(),
            cancel.clone(),
            |_| async {},
        ));
        tokio::time::timeout(Duration::from_secs(5), seen.notified())
            .await
            .unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }
}
