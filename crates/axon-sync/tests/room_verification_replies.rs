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
    routing::{get, post, put},
    Json,
};
use futures_util::StreamExt;
use matrix_sdk::ruma::{device_id, user_id, DeviceId, MilliSecondsSinceUnixEpoch, UserId};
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

/// Delivers two requests in a room, and returns the type of each reply and the
/// request that it answers, in the order of the requests.
async fn replies(encrypted: bool) -> Vec<(String, Value)> {
    let bob = user_id!("@bob:localhost");
    let device = device_id!("BOBDEVICE");
    let me = user_id!("@me:localhost");
    let phone = device_id!("MEPHONE");
    let device_keys = |user: &'static UserId, device: &'static DeviceId| async move {
        let machine = OlmMachine::new(user, device).await;
        let (_, upload) = machine.upload_device_keys().await.unwrap().unwrap();
        upload.device_keys.unwrap()
    };
    let keys = json!({
        "device_keys": {
            bob: { device: device_keys(bob, device).await },
            me: { phone: device_keys(me, phone).await },
        },
        "failures": {},
    });
    let join = |user: &str| {
        json!({
            "type": "m.room.member",
            "state_key": user,
            "sender": user,
            "event_id": format!("$join-{user}"),
            "origin_server_ts": 1,
            "content": { "membership": "join" },
        })
    };
    let mut state = vec![join(ME), join(bob.as_str())];
    let members = json!({ "chunk": state });
    if encrypted {
        state.push(json!({
            "type": "m.room.encryption",
            "state_key": "",
            "sender": ME,
            "event_id": "$encryption",
            "origin_server_ts": 1,
            "content": { "algorithm": "m.megolm.v1.aes-sha2" },
        }));
    }
    let sliding_sync = move |since: Option<String>, body: Value| {
        let rooms = if since.is_some() {
            json!({})
        } else {
            json!({ ROOM: {
                "initial": true,
                "bump_stamp": 1,
                "required_state": state,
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
        // What an encrypted room needs before the first message: its members,
        // and a session with each of their devices. This one has no keys left.
        .route(
            "/_matrix/client/v3/rooms/{room_id}/members",
            get(move || async move { Json(members) }),
        )
        .route(
            "/_matrix/client/v3/keys/claim",
            post(|| async { Json(json!({ "one_time_keys": {}, "failures": {} })) }),
        )
        .route(
            "/_matrix/client/v3/sendToDevice/{event_type}/{txn_id}",
            put(|| async { Json(json!({})) }),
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

    // The SDK ignores a request from a device whose keys it does not have. In an
    // encrypted room, it also waits a few seconds for a member with no known
    // device, unless the encryption connection has queried their keys.
    let encryption = client.encryption();
    for (user, device) in [(bob, device), (me, phone)] {
        encryption.request_user_identity(user).await.unwrap();
        assert!(encryption.get_device(user, device).await.unwrap().is_some());
    }

    let room_list = RoomListService::new(client).await.unwrap();
    let sync = tokio::spawn(async move {
        let stream = room_list.sync();
        futures_util::pin_mut!(stream);
        while stream.next().await.is_some() {}
    });
    let _ = tokio::time::timeout(Duration::from_secs(4), async {
        while sent.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    sync.abort();

    let mut sent = sent.lock().unwrap().clone();
    sent.sort_by_key(|(_, answered)| answered.to_string());
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_go_out_on_the_room_list_connection() {
    let cancel = |event_id: &str| ("m.key.verification.cancel".to_owned(), json!(event_id));
    assert_eq!(replies(false).await, [cancel("$first"), cancel("$second")]);
}

/// A direct message is usually encrypted. Then the first reply also queries the
/// members and their keys, and shares the room key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replies_go_out_in_an_encrypted_room() {
    let encrypted = |event_id: &str| ("m.room.encrypted".to_owned(), json!(event_id));
    assert_eq!(
        replies(true).await,
        [encrypted("$first"), encrypted("$second")]
    );
}
