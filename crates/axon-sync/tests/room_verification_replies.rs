//! A verification in a room must not wait for the encryption connection (#1625).
//!
//! The SDK queues its automatic replies, and stock matrix-sdk 0.21.0 sends the
//! queue only from the sliding-sync connection with the e2ee extension. The
//! events of a verification in a room arrive on the room-list connection, so
//! each reply waited for the other connection's long poll, up to 30 seconds.
//!
//! Here only the room-list connection runs, so nothing else can send a reply.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::Path,
    routing::{post, put},
    Json,
};
use futures_util::StreamExt;
use matrix_sdk::ruma::{device_id, user_id, MilliSecondsSinceUnixEpoch};
use matrix_sdk_base::crypto::OlmMachine;
use matrix_sdk_ui::RoomListService;
use serde_json::{json, Value};

const ROOM: &str = "!dm:localhost";
const ME: &str = "@me:localhost";

/// A request from `@bob:localhost`. The SDK cancels both of two requests that
/// are open at once, which is the simplest way to have it queue a reply.
fn request(event_id: &str) -> Value {
    json!({
        "type": "m.room.message",
        "event_id": event_id,
        "sender": "@bob:localhost",
        "origin_server_ts": MilliSecondsSinceUnixEpoch::now(),
        "content": {
            "msgtype": "m.key.verification.request",
            "body": "verification request",
            "from_device": "BOBDEVICE",
            "methods": ["m.sas.v1"],
            "to": ME,
        },
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_go_out_on_the_room_list_connection() {
    let bob = user_id!("@bob:localhost");
    let device = device_id!("BOBDEVICE");
    let (_, upload) = OlmMachine::new(bob, device)
        .await
        .upload_device_keys()
        .await
        .unwrap()
        .unwrap();
    let keys = json!({
        "device_keys": { bob: { device: upload.device_keys.unwrap() } },
        "failures": {},
    });
    let sliding_sync = |since: Option<String>, body: Value| {
        let rooms = if since.is_some() {
            json!({})
        } else {
            json!({ ROOM: {
                "initial": true,
                "bump_stamp": 1,
                "required_state": [{
                    "type": "m.room.member",
                    "state_key": ME,
                    "sender": ME,
                    "event_id": "$join",
                    "origin_server_ts": 1,
                    "content": { "membership": "join" },
                }],
                "timeline": [request("$first"), request("$second")],
            }})
        };
        json!({
            "txn_id": body.get("txn_id").cloned().unwrap_or(Value::Null),
            "pos": "1",
            "lists": { "all_rooms": { "count": 1 } },
            "rooms": rooms,
        })
    };
    let sent = Arc::new(Mutex::new(Vec::new()));
    let router = common::homeserver(sliding_sync)
        .route(
            "/_matrix/client/v3/keys/query",
            post(move || async move { Json(keys) }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/send/{event_type}/{txn_id}",
            put({
                let sent = sent.clone();
                move |Path((_, event_type, _)): Path<(String, String, String)>,
                      Json(body): Json<Value>| async move {
                    let answered = body["m.relates_to"]["event_id"].clone();
                    sent.lock().unwrap().push((event_type, answered));
                    Json(json!({ "event_id": "$reply" }))
                }
            }),
        );
    let client = common::client_for(common::serve(router).await).await;

    // The SDK ignores a request from a device whose keys it does not have.
    let encryption = client.encryption();
    encryption.request_user_identity(bob).await.unwrap();
    assert!(encryption.get_device(bob, device).await.unwrap().is_some());

    let room_list = RoomListService::new(client).await.unwrap();
    let sync = tokio::spawn(async move {
        let stream = room_list.sync();
        futures_util::pin_mut!(stream);
        while stream.next().await.is_some() {}
    });
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while sent.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    sync.abort();

    let mut sent = sent.lock().unwrap().clone();
    sent.sort_by_key(|(_, answered)| answered.to_string());
    let cancel = |event_id: &str| ("m.key.verification.cancel".to_owned(), json!(event_id));
    assert_eq!(sent, [cancel("$first"), cancel("$second")]);
}
