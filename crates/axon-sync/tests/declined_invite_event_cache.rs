//! Declining an invite must not break later sliding-sync passes (#1387).
//!
//! `Room::leave()` on an invited room forgets it. In matrix-sdk 0.20.0,
//! `EventCache::forget_room` drops the room's cache object but leaves its
//! cache state registered (matrix-org/matrix-rust-sdk#7442). When the
//! homeserver then reports the room as left, the room list's sync processing
//! asks the event cache for the room, gets `CacheStateAlreadyExists`, and
//! fails without committing its position. The homeserver sends the same
//! update again, and with offline mode the service loops `Offline` →
//! `Running` for good. The vendored SDK carries the upstream fix
//! (`crates/third-party/matrix-sdk-forget-room.patch`); this test fails
//! without it.
//!
//! The homeserver is a loopback stand-in. It answers sliding sync as Synapse
//! does: it sends each update once, and again only to a client that asks from
//! the same `pos`, so a client that fails to process the leave gets it again.
//! It answers `/versions` at once, as Synapse does, which is what lets offline
//! mode restart the failing pass straight away.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    extract::{Query, State as AxumState},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    ruma::{api::MatrixVersion, room_id, user_id},
    store::RoomLoadSettings,
    Client, RoomState, SessionMeta, SessionTokens,
};
use matrix_sdk_ui::sync_service::{State, SyncService};
use serde_json::{json, Value};

const ROOM: &str = "!declined:localhost";
const ME: &str = "@me:localhost";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Phase {
    /// The room is an invite.
    #[default]
    Invited,
    /// The invite was declined; the next room-list pass reports the leave.
    Declined,
}

/// One room-list update, sent as Synapse sends it: in the next response, and
/// again only to a request from the same `pos`, because a client that asks
/// from it again has not accepted the update.
#[derive(Default)]
struct Update {
    /// The `pos` the update was first sent after; `Some(None)` if it was sent
    /// in answer to the connection's first request.
    sent_after: Mutex<Option<Option<String>>>,
    times_sent: AtomicUsize,
}

impl Update {
    /// Whether the response to a request from `since` carries the update.
    fn send_after(&self, since: &Option<String>) -> bool {
        let mut sent_after = self.sent_after.lock().unwrap();
        let send = match &*sent_after {
            None => {
                *sent_after = Some(since.clone());
                true
            }
            Some(first) => first == since,
        };
        if send {
            self.times_sent.fetch_add(1, Ordering::SeqCst);
        }
        send
    }
}

#[derive(Default)]
struct Homeserver {
    phase: Mutex<Phase>,
    invite: Update,
    leave: Update,
    room_list_pos: AtomicUsize,
    encryption_pos: AtomicUsize,
    /// The client asked from a position after the leave update.
    leave_acknowledged: AtomicBool,
}

impl Homeserver {
    fn sliding_sync(&self, since: Option<String>, body: &Value) -> Value {
        let txn_id = body.get("txn_id").cloned().unwrap_or(Value::Null);
        if body["conn_id"] == "encryption" {
            let pos = self.encryption_pos.fetch_add(1, Ordering::SeqCst) + 1;
            return json!({ "txn_id": txn_id, "pos": pos.to_string() });
        }

        let phase = *self.phase.lock().unwrap();
        let rooms = match phase {
            Phase::Invited if !self.invite.send_after(&since) => json!({}),
            Phase::Invited => json!({
                ROOM: {
                    "initial": true,
                    "bump_stamp": 1,
                    "invite_state": [
                        {
                            "type": "m.room.create",
                            "state_key": "",
                            "sender": "@bob:localhost",
                            "content": { "room_version": "11", "creator": "@bob:localhost" }
                        },
                        {
                            "type": "m.room.member",
                            "state_key": ME,
                            "sender": "@bob:localhost",
                            "content": { "membership": "invite" }
                        }
                    ]
                }
            }),
            Phase::Declined => {
                if self.leave.send_after(&since) {
                    let leave = json!({
                        "type": "m.room.member",
                        "state_key": ME,
                        "sender": ME,
                        "event_id": "$leave",
                        "origin_server_ts": 2,
                        "content": { "membership": "leave" }
                    });
                    json!({ ROOM: {
                        "bump_stamp": 2,
                        "required_state": [leave],
                        "timeline": [leave],
                    }})
                } else {
                    self.leave_acknowledged.store(true, Ordering::SeqCst);
                    json!({})
                }
            }
        };
        let pos = self.room_list_pos.fetch_add(1, Ordering::SeqCst) + 1;
        json!({
            "txn_id": txn_id,
            "pos": pos.to_string(),
            "lists": { "all_rooms": { "count": 1 } },
            "rooms": rooms,
        })
    }
}

async fn serve(homeserver: Arc<Homeserver>) -> SocketAddr {
    let router = Router::new()
        .route(
            "/_matrix/client/unstable/org.matrix.simplified_msc3575/sync",
            post(
                |AxumState(homeserver): AxumState<Arc<Homeserver>>,
                 Query(query): Query<HashMap<String, String>>,
                 Json(body): Json<Value>| async move {
                    // A long poll would wait here; a short pause keeps the
                    // loop from spinning.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Json(homeserver.sliding_sync(query.get("pos").cloned(), &body))
                },
            ),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/leave",
            post(|| async { Json(json!({})) }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/forget",
            post(|| async { Json(json!({})) }),
        )
        .route(
            "/_matrix/client/versions",
            get(|| async { Json(json!({ "versions": ["v1.11"] })) }),
        )
        // Key uploads, key queries and account data: none of them matter
        // here, and the SDK carries on when they fail.
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "errcode": "M_UNRECOGNIZED", "error": "not served" })),
            )
        })
        .with_state(homeserver);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

async fn client_for(addr: SocketAddr) -> Client {
    let client = Client::builder()
        .homeserver_url(format!("http://{addr}"))
        .server_versions([MatrixVersion::V1_11])
        .build()
        .await
        .expect("client against the stand-in homeserver");
    client
        .matrix_auth()
        .restore_session(
            MatrixSession {
                meta: SessionMeta {
                    user_id: user_id!("@me:localhost").to_owned(),
                    device_id: "MEDEVICE".into(),
                },
                tokens: SessionTokens {
                    access_token: "me-token".to_owned(),
                    refresh_token: None,
                },
            },
            RoomLoadSettings::default(),
        )
        .await
        .expect("restore a session");
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declining_an_invite_keeps_sync_running() {
    let homeserver = Arc::new(Homeserver::default());
    let client = client_for(serve(homeserver.clone()).await).await;
    let room_id = room_id!("!declined:localhost");

    // As `run_account` builds it.
    let sync_service = SyncService::builder(client.clone())
        .with_room_list_timeline_limit(20)
        .with_offline_mode()
        .build()
        .await
        .unwrap();
    let mut states = sync_service.state();
    sync_service.start().await;

    // Wait for the invite to arrive.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !client
            .get_room(room_id)
            .is_some_and(|room| room.state() == RoomState::Invited)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the invite never arrived");

    // Decline it, as `Gateway::leave` does. The invite is not sent again, so
    // no response can bring the room back before the leave update.
    client.get_room(room_id).unwrap().leave().await.unwrap();
    *homeserver.phase.lock().unwrap() = Phase::Declined;

    // Count offline transitions until the client moves past the leave
    // update, or for 10 s if it never does.
    let offline = Arc::new(AtomicUsize::new(0));
    let watcher = {
        let offline = offline.clone();
        tokio::spawn(async move {
            while let Some(state) = states.next().await {
                if matches!(state, State::Offline) {
                    offline.fetch_add(1, Ordering::SeqCst);
                }
            }
        })
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while !homeserver.leave_acknowledged.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let acknowledged = homeserver.leave_acknowledged.load(Ordering::SeqCst);
    let leave_updates = homeserver.leave.times_sent.load(Ordering::SeqCst);
    let room_state = client.get_room(room_id).map(|room| room.state());
    sync_service.stop().await;
    watcher.abort();
    let offline = offline.load(Ordering::SeqCst);

    assert_eq!(
        offline, 0,
        "sync went offline {offline} times after the invite was declined \
         (the leave update was sent {leave_updates} times)"
    );
    assert!(
        acknowledged,
        "the client never moved past the leave update (sent {leave_updates} times)"
    );
    assert_eq!(room_state, Some(RoomState::Left));
}
