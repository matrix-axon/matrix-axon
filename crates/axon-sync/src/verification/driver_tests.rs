//! [`drive_request`] and [`on_incoming_room_request`] against a real SDK client
//! and a stub homeserver.
//!
//! The peer is another device of the same user. Its events are plain JSON,
//! because none of these tests goes past the start of SAS.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::api::MatrixVersion;
use matrix_sdk::ruma::{device_id, room_id, user_id, DeviceId, MilliSecondsSinceUnixEpoch, UserId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::{SessionMeta, SessionTokens, SqliteCryptoStore, SqliteStoreConfig};
use matrix_sdk_base::crypto::store::types::{Changes, IdentityChanges};
use matrix_sdk_base::crypto::store::CryptoStore;
use matrix_sdk_base::crypto::{OlmMachine, UserIdentity, UserIdentityData};
use serde_json::{json, Value};

use super::*;

const REQUEST: &str = "m.key.verification.request";
const READY: &str = "m.key.verification.ready";
const START: &str = "m.key.verification.start";
const ACCEPT: &str = "m.key.verification.accept";
const CANCEL: &str = "m.key.verification.cancel";

fn own() -> &'static UserId {
    user_id!("@alice:localhost")
}

fn peer_device() -> &'static DeviceId {
    device_id!("PEER")
}

fn room() -> &'static RoomId {
    room_id!("!dm:localhost")
}

/// What the stub homeserver serves and has received.
#[derive(Default)]
struct Homeserver {
    keys: Mutex<Value>,
    /// To-device events for the next sync response.
    inbox: Mutex<Vec<Value>>,
    /// Timeline events of [`room`] for the next sync response.
    timeline: Mutex<Vec<Value>>,
    /// The to-device events the client sent: type and content.
    sent: Mutex<Vec<(String, Value)>>,
    /// The event type whose sends never get a response.
    stalled: Mutex<Option<&'static str>>,
    /// The event type whose sends are refused.
    refused: Mutex<Option<&'static str>>,
}

impl Homeserver {
    async fn serve(self: Arc<Self>) -> String {
        type Hs = State<Arc<Homeserver>>;
        let app = Router::new()
            .route(
                "/_matrix/client/v3/keys/query",
                post(|State(hs): Hs| async move { Json(hs.keys.lock().unwrap().clone()) }),
            )
            .route(
                "/_matrix/client/v3/keys/device_signing/upload",
                post(|State(hs): Hs, Json(body): Json<Value>| async move {
                    let mut keys = hs.keys.lock().unwrap();
                    for (plural, single) in [
                        ("master_keys", "master_key"),
                        ("self_signing_keys", "self_signing_key"),
                        ("user_signing_keys", "user_signing_key"),
                    ] {
                        keys[plural] = json!({ own(): body[single] });
                    }
                    Json(json!({}))
                }),
            )
            .route(
                "/_matrix/client/v3/sendToDevice/{event_type}/{txn_id}",
                put(
                    |State(hs): Hs,
                     Path((event_type, _)): Path<(String, String)>,
                     Json(body): Json<Value>| async move {
                        let content =
                            body["messages"][own().as_str()][peer_device().as_str()].clone();
                        let refused = *hs.refused.lock().unwrap() == Some(event_type.as_str());
                        let stalled = *hs.stalled.lock().unwrap() == Some(event_type.as_str());
                        hs.sent.lock().unwrap().push((event_type, content));
                        if stalled {
                            std::future::pending::<()>().await;
                        }
                        if refused {
                            let error = json!({ "errcode": "M_FORBIDDEN", "error": "refused" });
                            return (StatusCode::FORBIDDEN, Json(error));
                        }
                        (StatusCode::OK, Json(json!({})))
                    },
                ),
            )
            .route(
                "/_matrix/client/v3/sync",
                get(|State(hs): Hs| async move {
                    let events = std::mem::take(&mut *hs.inbox.lock().unwrap());
                    let timeline = std::mem::take(&mut *hs.timeline.lock().unwrap());
                    // The SDK skips a response whose token it has seen.
                    let token = Uuid::new_v4().to_string();
                    Json(json!({
                        "next_batch": token,
                        "to_device": { "events": events },
                        "rooms": { "join": { room(): { "timeline": { "events": timeline } } } },
                    }))
                }),
            )
            .fallback(|| async { Json(json!({ "one_time_key_counts": {}, "failures": {} })) })
            .with_state(self);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }
}

struct Fixture {
    homeserver: Arc<Homeserver>,
    client: Client,
    registry: FlowRegistry,
    account_id: Uuid,
    frames: broadcast::Receiver<LiveFrame>,
    live_tx: broadcast::Sender<LiveFrame>,
    store_dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let peer = OlmMachine::new(own(), peer_device()).await;
        let (_, upload) = peer.upload_device_keys().await.unwrap().unwrap();
        let homeserver = Arc::new(Homeserver::default());
        *homeserver.keys.lock().unwrap() = json!({
            "device_keys": { own(): { peer_device(): upload.device_keys.unwrap() } },
            "failures": {},
        });
        let url = homeserver.clone().serve().await;

        let store_dir = tempfile::tempdir().unwrap();
        let client = Client::builder()
            .homeserver_url(url)
            .server_versions([MatrixVersion::V1_11])
            .sqlite_store_with_config_and_cache_path(
                SqliteStoreConfig::new(store_dir.path()),
                None::<&std::path::Path>,
            )
            .build()
            .await
            .unwrap();
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SessionMeta {
                        user_id: own().to_owned(),
                        device_id: "AXON".into(),
                    },
                    tokens: SessionTokens {
                        access_token: "fixture".into(),
                        refresh_token: None,
                    },
                },
                RoomLoadSettings::default(),
            )
            .await
            .unwrap();
        let encryption = client.encryption();
        encryption.wait_for_e2ee_initialization_tasks().await;
        encryption.bootstrap_cross_signing(None).await.unwrap();
        encryption
            .request_user_identity(own())
            .await
            .unwrap()
            .expect("own identity");

        let (live_tx, frames) = broadcast::channel(16);
        Self {
            homeserver,
            client,
            registry: new_registry(),
            account_id: Uuid::new_v4(),
            frames,
            live_tx,
            store_dir,
        }
    }

    /// Deliver a to-device event from the peer.
    async fn receive(&self, event_type: &str, content: Value) {
        self.homeserver.inbox.lock().unwrap().push(json!({
            "type": event_type, "sender": own(), "content": content,
        }));
        self.client
            .sync_once(SyncSettings::new().timeout(Duration::ZERO))
            .await
            .unwrap();
    }

    /// A request that we sent and the peer answered, offering `methods`.
    async fn answered_request(&self, methods: &[&str]) -> VerificationRequest {
        let device = self
            .client
            .encryption()
            .get_device(own(), peer_device())
            .await
            .unwrap()
            .expect("peer device");
        let request = device
            .request_verification_with_methods(sas_only())
            .await
            .unwrap();
        self.receive(
            READY,
            json!({
                "from_device": peer_device(),
                "transaction_id": request.flow_id(),
                "methods": methods,
            }),
        )
        .await;
        assert!(request.is_ready());
        request
    }

    /// A request from the peer, which the driver has yet to accept.
    async fn incoming_request(&self) -> VerificationRequest {
        self.receive(
            REQUEST,
            json!({
                "from_device": peer_device(),
                "transaction_id": "incoming",
                "methods": ["m.sas.v1"],
                "timestamp": MilliSecondsSinceUnixEpoch::now(),
            }),
        )
        .await;
        self.client
            .encryption()
            .get_verification_request(own(), "incoming")
            .await
            .expect("incoming request")
    }

    /// Deliver a room request from `sender`'s device `PEER` to `to`, through the
    /// handler that the engine registers. Returns the rooms it tracks.
    async fn receive_in_room(&self, sender: &UserId, to: &UserId) -> VerificationRooms {
        let rooms = VerificationRooms::new();
        self.client
            .add_event_handler_context(VerificationListenerCtx {
                account_id: self.account_id,
                registry: self.registry.clone(),
                live_tx: self.live_tx.clone(),
                tracker: TaskTracker::new(),
                cancel: CancellationToken::new(),
                rooms: rooms.clone(),
                handled_room_events: HandledRoomEvents::default(),
            });
        self.client.add_event_handler(on_incoming_room_request);
        self.homeserver.timeline.lock().unwrap().push(json!({
            "type": "m.room.message",
            "event_id": "$request",
            "sender": sender,
            "origin_server_ts": MilliSecondsSinceUnixEpoch::now(),
            "content": {
                "msgtype": REQUEST,
                "body": "verification request",
                "from_device": peer_device(),
                "methods": ["m.sas.v1"],
                "to": to,
            },
        }));
        self.client
            .sync_once(SyncSettings::new().timeout(Duration::ZERO))
            .await
            .unwrap();
        rooms
    }

    /// Register `request` and spawn its driver.
    fn drive(&self, request: &VerificationRequest) {
        let cancel = CancellationToken::new();
        self.registry.lock().unwrap().insert(
            (self.account_id, request.flow_id().to_owned()),
            FlowEntry {
                request: Some(request.clone()),
                sas: None,
                target_user_id: own().to_string(),
                target_device_id: Some(peer_device().to_string()),
                room_id: None,
                terminal: None,
                terminal_at: None,
                driver_cancel: cancel.clone(),
                driver_handle: None,
            },
        );
        tokio::spawn(drive_request(
            request.clone(),
            FlowDriverCtx {
                account_id: self.account_id,
                target_user_id: own().to_string(),
                target_device_id: Some(peer_device().to_string()),
                registry: self.registry.clone(),
                live_tx: self.live_tx.clone(),
                rooms: VerificationRooms::new(),
                cancel,
                client: self.client.clone(),
            },
        ));
    }

    /// Store `identity` as our public identity, behind the running client's
    /// back. The client keeps its private keys in memory.
    async fn store_own_identity(&self, identity: UserIdentityData) {
        let store = SqliteCryptoStore::open(self.store_dir.path(), None)
            .await
            .unwrap();
        store
            .save_changes(Changes {
                identities: IdentityChanges {
                    changed: vec![identity],
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();
    }

    async fn own_identity(&self) -> UserIdentityData {
        SqliteCryptoStore::open(self.store_dir.path(), None)
            .await
            .unwrap()
            .get_user_identity(own())
            .await
            .unwrap()
            .expect("own identity")
    }

    fn sent(&self, event_type: &str) -> usize {
        let sent = self.homeserver.sent.lock().unwrap();
        sent.iter().filter(|(kind, _)| kind == event_type).count()
    }

    async fn wait_until_sent(&self, event_type: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.sent(event_type) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{event_type} was not sent"));
    }

    /// Wait for the `cancelled` frame and return its reason, which has to be
    /// the one that the registry replays to clients.
    async fn cancelled(&mut self, request: &VerificationRequest) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let LiveFrame::Verification(frame) = self.frames.recv().await.unwrap() {
                    if frame.kind == VerificationFrameKind::Cancelled {
                        return frame;
                    }
                }
            }
        })
        .await
        .expect("the verification reaches an outcome");
        let reason = frame.outcome.expect("cancel reason");

        let registry = self.registry.lock().unwrap();
        let entry = &registry[&(self.account_id, request.flow_id().to_owned())];
        assert!(matches!(
            &entry.terminal,
            Some(TerminalOutcome::Cancelled(Some(stored))) if *stored == reason
        ));
        reason
    }
}

/// A public identity for our user that our client has no private keys for.
async fn foreign_identity() -> UserIdentityData {
    let machine = OlmMachine::new(own(), device_id!("FOREIGN")).await;
    machine.bootstrap_cross_signing(true).await.unwrap();
    match machine.get_identity(own(), None).await.unwrap() {
        Some(UserIdentity::Own(identity)) => UserIdentityData::Own((*identity).clone()),
        _ => panic!("own identity"),
    }
}

fn start_from_peer(flow_id: &str) -> Value {
    json!({
        "from_device": peer_device(),
        "transaction_id": flow_id,
        "method": "m.sas.v1",
        "key_agreement_protocols": ["curve25519-hkdf-sha256"],
        "hashes": ["sha256"],
        "message_authentication_codes": ["hkdf-hmac-sha256.v2"],
        "short_authentication_string": ["decimal", "emoji"],
    })
}

/// The SDK refuses to start SAS while our private cross-signing keys do not
/// match our public identity. The flow must not wait for the peer forever.
#[tokio::test]
async fn a_sas_that_cannot_start_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    fixture.store_own_identity(foreign_identity().await).await;
    assert!(request.start_sas().await.is_err());
    assert!(request.is_ready());

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "could not start SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
    assert_eq!(fixture.sent(START), 0);
}

#[tokio::test]
async fn sas_starts_once_the_identity_matches_again() {
    let fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    let identity = fixture.own_identity().await;
    fixture.store_own_identity(foreign_identity().await).await;
    assert!(request.start_sas().await.is_err());

    fixture.drive(&request);
    // Between the first attempt and the retry.
    tokio::time::sleep(REQUESTER_START_DELAY + START_SAS_RETRY_DELAY / 2).await;
    assert_eq!(fixture.sent(START), 0);
    fixture.store_own_identity(identity).await;

    fixture.wait_until_sent(START).await;
    assert_eq!(fixture.sent(CANCEL), 0);
}

#[tokio::test]
async fn a_peer_without_sas_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.qr_code.show.v1"]).await;

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "the other device does not support SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1);
    assert_eq!(fixture.sent(START), 0);
}

/// Another device answered the request first. We must not have started SAS by
/// the time the cancel arrives.
#[tokio::test]
async fn a_responder_does_not_start_a_flow_it_lost() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    fixture
        .receive(
            CANCEL,
            json!({
                "transaction_id": request.flow_id(),
                "code": "m.accepted",
                "reason": "accepted by a different device",
            }),
        )
        .await;

    fixture.cancelled(&request).await;
    tokio::time::sleep(RESPONDER_START_DELAY).await;
    assert_eq!(fixture.sent(START), 0);
}

#[tokio::test]
async fn a_responder_uses_the_start_of_the_requester() {
    let fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    fixture
        .receive(START, start_from_peer(request.flow_id()))
        .await;

    fixture.wait_until_sent(ACCEPT).await;
    tokio::time::sleep(RESPONDER_START_DELAY).await;
    assert_eq!(fixture.sent(START), 0);
    assert_eq!(fixture.sent(CANCEL), 0);
}

/// Some clients expect the responder to start.
#[tokio::test]
async fn a_responder_starts_when_the_requester_does_not() {
    let fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    let ready = std::time::Instant::now();
    fixture.wait_until_sent(START).await;
    assert!(ready.elapsed() >= RESPONDER_START_DELAY / 2);
    assert_eq!(fixture.sent(CANCEL), 0);
}

#[tokio::test]
async fn a_request_whose_accept_times_out_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    *fixture.homeserver.stalled.lock().unwrap() = Some(READY);

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "timed out accepting the verification request"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

#[tokio::test]
async fn a_sas_whose_accept_times_out_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    *fixture.homeserver.stalled.lock().unwrap() = Some(ACCEPT);
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    fixture
        .receive(START, start_from_peer(request.flow_id()))
        .await;

    assert_eq!(
        fixture.cancelled(&request).await,
        "timed out accepting SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

#[tokio::test]
async fn a_sas_whose_start_times_out_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    *fixture.homeserver.stalled.lock().unwrap() = Some(START);

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "timed out starting SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

/// The peer may need a moment before it can handle our start.
#[tokio::test]
async fn a_requester_waits_before_it_starts() {
    let fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;

    let ready = std::time::Instant::now();
    fixture.drive(&request);

    fixture.wait_until_sent(START).await;
    assert!(ready.elapsed() >= REQUESTER_START_DELAY);
    assert_eq!(fixture.sent(CANCEL), 0);
}

#[tokio::test]
async fn a_requester_uses_the_start_of_the_responder() {
    let fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    fixture.drive(&request);

    fixture
        .receive(START, start_from_peer(request.flow_id()))
        .await;

    fixture.wait_until_sent(ACCEPT).await;
    tokio::time::sleep(REQUESTER_START_DELAY).await;
    assert_eq!(fixture.sent(START), 0);
    assert_eq!(fixture.sent(CANCEL), 0);
}

#[test]
fn two_axon_servers_do_not_start_together() {
    assert!(REQUESTER_START_DELAY > RESPONDER_START_DELAY);
}

/// `m.user` does not always mean that a person cancelled.
#[tokio::test]
async fn a_cancel_does_not_blame_the_user() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    fixture
        .receive(
            CANCEL,
            json!({
                "transaction_id": request.flow_id(),
                "code": "m.user",
                "reason": "The user cancelled the verification.",
            }),
        )
        .await;

    assert_eq!(
        fixture.cancelled(&request).await,
        "The verification was cancelled."
    );
}

#[tokio::test]
async fn a_sas_whose_start_cannot_be_sent_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    *fixture.homeserver.refused.lock().unwrap() = Some(START);

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "could not start SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

#[tokio::test]
async fn a_request_whose_accept_cannot_be_sent_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    *fixture.homeserver.refused.lock().unwrap() = Some(READY);

    fixture.drive(&request);

    assert_eq!(
        fixture.cancelled(&request).await,
        "could not accept the verification request"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

#[tokio::test]
async fn a_sas_whose_accept_cannot_be_sent_is_cancelled() {
    let mut fixture = Fixture::new().await;
    let request = fixture.incoming_request().await;
    *fixture.homeserver.refused.lock().unwrap() = Some(ACCEPT);
    fixture.drive(&request);
    fixture.wait_until_sent(READY).await;

    fixture
        .receive(START, start_from_peer(request.flow_id()))
        .await;

    assert_eq!(
        fixture.cancelled(&request).await,
        "could not accept SAS verification"
    );
    assert_eq!(fixture.sent(CANCEL), 1, "the peer is told");
}

/// The SDK allows one verification per user at a time, so a request that stays
/// open after its SAS failed would cancel the next one.
#[tokio::test]
async fn a_failed_sas_does_not_cancel_the_next_request() {
    let mut fixture = Fixture::new().await;
    let request = fixture.answered_request(&["m.sas.v1"]).await;
    fixture.drive(&request);
    fixture.wait_until_sent(START).await;

    fixture
        .receive(
            ACCEPT,
            json!({
                "transaction_id": request.flow_id(),
                "method": "m.sas.v1",
                "key_agreement_protocol": "curve25519-hkdf-sha256",
                "hash": "unknown",
                "message_authentication_code": "hkdf-hmac-sha256.v2",
                "short_authentication_string": ["emoji"],
                "commitment": "",
            }),
        )
        .await;
    fixture.cancelled(&request).await;

    // This asserts that the new request is ready.
    fixture.answered_request(&["m.sas.v1"]).await;
}

/// Our user verifies someone else from another device. That is between the
/// other device and that person.
#[tokio::test]
async fn our_own_request_to_someone_else_is_ignored() {
    let fixture = Fixture::new().await;
    let bob = user_id!("@bob:localhost");

    fixture.receive_in_room(own(), bob).await;

    assert_eq!(fixture.sent(REQUEST), 0, "no request to our own device");
    assert!(fixture.registry.lock().unwrap().is_empty());
}

/// A client that verifies our own devices through a room gets an answer.
#[tokio::test]
async fn our_own_request_to_ourselves_is_answered() {
    let fixture = Fixture::new().await;

    fixture.receive_in_room(own(), own()).await;

    assert_eq!(fixture.sent(REQUEST), 1);
    assert_eq!(fixture.registry.lock().unwrap().len(), 1);
}

/// Two other members of a group room verify each other.
#[tokio::test]
async fn a_request_between_other_users_does_not_track_the_room() {
    let fixture = Fixture::new().await;
    let (bob, carol) = (user_id!("@bob:localhost"), user_id!("@carol:localhost"));

    let rooms = fixture.receive_in_room(bob, carol).await;

    assert!(rooms.live_candidates(fixture.account_id).is_empty());
    assert!(fixture.registry.lock().unwrap().is_empty());
}
