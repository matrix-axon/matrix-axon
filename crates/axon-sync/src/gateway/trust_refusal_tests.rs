//! Insecure-device send refusals become typed errors (ADR 0136 decision 7).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_core::insecure_devices::SendTrustRefusal;
use axum::{
    extract::State,
    routing::{post, put},
    Json, Router,
};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    ruma::{
        api::MatrixVersion, device_id, events::reaction::ReactionEventContent,
        events::relation::Annotation, events::room::encryption::RoomEncryptionEventContent,
        events::room::message::RoomMessageEventContent, owned_device_id, owned_event_id,
        owned_user_id, room_id, serde::Raw, UserId,
    },
    store::RoomLoadSettings,
    Client, RoomInfo, RoomState, SessionMeta, SessionTokens, StateChanges,
};
use matrix_sdk_base::crypto::{CollectStrategy, OlmMachine};
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    log_trust_refusal, map_preview_send_error, map_sdk_err, map_send_err, trust_refusal, OlmError,
};
use crate::error::GatewayError;
use matrix_sdk_base::crypto::SessionRecipientCollectionError as Collection;

fn collection_error(error: Collection) -> matrix_sdk::Error {
    OlmError::SessionRecipientCollectionError(error).into()
}

#[test]
fn own_trust_refusals_map_to_their_codes() {
    for (error, refusal, code) in [
        (
            Collection::CrossSigningNotSetup,
            SendTrustRefusal::CrossSigningNotSetUp,
            "cross_signing_not_set_up",
        ),
        (
            Collection::SendingFromUnverifiedDevice,
            SendTrustRefusal::OwnDeviceNotCrossSigned,
            "own_device_not_cross_signed",
        ),
    ] {
        match map_sdk_err(collection_error(error)) {
            GatewayError::TrustRefused(mapped) => {
                assert_eq!(mapped, refusal);
                assert_eq!(mapped.code(), code);
                assert!(mapped.user_ids().is_empty());
            }
            other => panic!("expected a trust refusal, got {other:?}"),
        }
    }
}

#[test]
fn a_changed_verified_identity_carries_sorted_unique_user_ids() {
    let error = collection_error(Collection::VerifiedUserChangedIdentity(vec![
        owned_user_id!("@zed:localhost"),
        owned_user_id!("@amy:localhost"),
        owned_user_id!("@zed:localhost"),
    ]));
    let GatewayError::TrustRefused(refusal) = map_sdk_err(error) else {
        panic!("expected a trust refusal");
    };
    assert_eq!(refusal.code(), "verified_user_changed_identity");
    assert_eq!(refusal.user_ids(), ["@amy:localhost", "@zed:localhost"]);
}

#[test]
fn the_preview_send_mapper_keeps_trust_refusals() {
    assert!(matches!(
        map_preview_send_error(collection_error(Collection::CrossSigningNotSetup)),
        GatewayError::TrustRefused(SendTrustRefusal::CrossSigningNotSetUp)
    ));
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// ADR 0136 decision 13: a refused send logs the account, room, code and
/// affected users at info; any other error logs nothing here.
#[test]
fn a_refused_send_logs_its_code_and_users_at_info() {
    // A second, inert dispatcher keeps a parallel test's callsite interest
    // from hiding the INFO event from this capture.
    let _inert = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let captured = CapturedLogs::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || writer.clone())
        .finish();
    let account_id = Uuid::new_v4();
    let room_id = room_id!("!encrypted:localhost");
    tracing::subscriber::with_default(subscriber, || {
        log_trust_refusal(
            account_id,
            room_id,
            GatewayError::TrustRefused(SendTrustRefusal::VerifiedUserChangedIdentity(vec![
                "@amy:localhost".into(),
            ])),
        );
        log_trust_refusal(account_id, room_id, GatewayError::Upstream("boom".into()));
    });
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<&str> = logs.lines().collect();
    assert_eq!(lines.len(), 1, "{logs}");
    let line = lines[0];
    assert!(line.contains("INFO"), "{line}");
    assert!(line.contains(&format!("account_id={account_id}")), "{line}");
    assert!(line.contains("room_id=!encrypted:localhost"), "{line}");
    assert!(
        line.contains("code=\"verified_user_changed_identity\""),
        "{line}"
    );
    assert!(
        line.contains("affected_user_ids=[\"@amy:localhost\"]"),
        "{line}"
    );
}

/// Raised only by `ErrorOnVerifiedUserProblem`, which Axon never configures,
/// so it keeps the generic upstream mapping rather than inventing a code.
#[test]
fn other_recipient_collection_errors_stay_generic() {
    let unsigned = BTreeMap::from([(
        owned_user_id!("@amy:localhost"),
        vec![owned_device_id!("PHONE")],
    )]);
    let error = collection_error(Collection::VerifiedUserHasUnsignedDevice(unsigned));
    assert!(trust_refusal(&error).is_none());
    assert!(matches!(map_sdk_err(error), GatewayError::Upstream(_)));
    assert!(trust_refusal(&OlmError::MissingSession.into()).is_none());
}

/// The trust state a stub homeserver's `/keys/query` reports for our user.
enum OwnTrust {
    /// No cross-signing keys at all.
    NoCrossSigning,
    /// Cross-signing keys exist, but nothing on this device verified them.
    UnverifiedIdentity,
}

/// What the fixture sends into its encrypted room.
enum Send {
    Message,
    Reaction,
}

/// Sends into an encrypted room under `CollectStrategy::IdentityBasedStrategy`
/// and returns the SDK's result, mapped as the gateway maps an event send,
/// and whether the event reached the homeserver.
async fn send_in_encrypted_room(trust: OwnTrust, send: Send) -> (Result<(), GatewayError>, bool) {
    let own = UserId::parse(format!("@send-{}:localhost", Uuid::new_v4().simple())).unwrap();
    let mut keys = json!({"device_keys": {}, "failures": {}});
    if let OwnTrust::UnverifiedIdentity = trust {
        let signer = OlmMachine::new(&own, device_id!("OTHER")).await;
        let signing = signer
            .bootstrap_cross_signing(true)
            .await
            .unwrap()
            .upload_signing_keys_req;
        keys["master_keys"] = json!({&own: signing.master_key});
        keys["self_signing_keys"] = json!({&own: signing.self_signing_key});
        keys["user_signing_keys"] = json!({&own: signing.user_signing_key});
    }
    let keys = Arc::new(Mutex::new(keys));
    let sent = Arc::new(AtomicBool::new(false));
    let event_sent = sent.clone();
    let server = Router::new()
        .route(
            "/_matrix/client/v3/keys/query",
            post(|State(keys): State<Arc<Mutex<Value>>>| async move {
                Json(keys.lock().unwrap().clone())
            }),
        )
        .route(
            "/_matrix/client/v3/keys/upload",
            post(|| async { Json(json!({"one_time_key_counts": {"signed_curve25519": 50}})) }),
        )
        .route(
            "/_matrix/client/v3/keys/claim",
            post(|| async { Json(json!({"one_time_keys": {}, "failures": {}})) }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/send/{event_type}/{txn_id}",
            put(move || {
                event_sent.store(true, Ordering::SeqCst);
                async { Json(json!({"event_id": "$sent:localhost"})) }
            }),
        )
        .with_state(keys);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let homeserver = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });

    let client = Client::builder()
        .homeserver_url(&homeserver)
        .server_versions([MatrixVersion::V1_11])
        .with_room_key_recipient_strategy(CollectStrategy::IdentityBasedStrategy)
        .build()
        .await
        .unwrap();
    let room_id = room_id!("!encrypted:localhost");
    let mut info = RoomInfo::new(room_id, RoomState::Joined);
    info.set_encryption_event(Some(
        RoomEncryptionEventContent::with_recommended_defaults().into(),
    ));
    info.mark_encryption_state_synced();
    info.mark_members_synced();
    let mut changes = StateChanges::default();
    changes.add_room(info);
    let member = Raw::from_json_string(
        json!({
            "type": "m.room.member", "state_key": &own, "sender": &own,
            "event_id": "$join:localhost", "origin_server_ts": 1,
            "content": {"membership": "join"}
        })
        .to_string(),
    )
    .unwrap();
    changes.add_state_event(room_id, member.deserialize().unwrap(), member);
    // Saved before the session is restored, which loads it into the client.
    client.state_store().save_changes(&changes).await.unwrap();
    client
        .matrix_auth()
        .restore_session(
            MatrixSession {
                meta: SessionMeta {
                    user_id: own.clone(),
                    device_id: owned_device_id!("AXON"),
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
    tokio::time::timeout(
        Duration::from_secs(5),
        client.encryption().wait_for_e2ee_initialization_tasks(),
    )
    .await
    .expect("SDK encryption initialization");

    let room = client.get_room(room_id).expect("fixture room");

    let result = tokio::time::timeout(Duration::from_secs(10), async {
        match send {
            Send::Message => room
                .send(RoomMessageEventContent::text_plain("hello"))
                .await
                .map(drop),
            Send::Reaction => room
                .send(ReactionEventContent::new(Annotation::new(
                    owned_event_id!("$target:localhost"),
                    "👍".to_owned(),
                )))
                .await
                .map(drop),
        }
    })
    .await
    .expect("the stub answers promptly")
    .map_err(map_send_err(Uuid::new_v4(), &room));
    server.abort();
    (result, sent.load(Ordering::SeqCst))
}

async fn refused_send(trust: OwnTrust) -> GatewayError {
    let (result, sent) = send_in_encrypted_room(trust, Send::Message).await;
    assert!(!sent, "a refused send never reaches the homeserver");
    result.expect_err("the identity-based strategy refuses this send")
}

#[tokio::test]
async fn a_real_sdk_send_without_cross_signing_is_typed() {
    assert!(matches!(
        refused_send(OwnTrust::NoCrossSigning).await,
        GatewayError::TrustRefused(SendTrustRefusal::CrossSigningNotSetUp)
    ));
}

#[tokio::test]
async fn a_real_sdk_send_from_an_unverified_identity_is_typed() {
    assert!(matches!(
        refused_send(OwnTrust::UnverifiedIdentity).await,
        GatewayError::TrustRefused(SendTrustRefusal::OwnDeviceNotCrossSigned)
    ));
}

/// matrix-sdk 0.19 sends `m.reaction` in plaintext even in an encrypted room,
/// so the setting never refuses a reaction and its route documents no trust
/// 409. If an SDK upgrade starts encrypting reactions, this fails and the
/// reaction route needs the refusal mapping and its 409 back.
#[tokio::test]
async fn a_reaction_is_not_refused_because_the_sdk_sends_it_unencrypted() {
    let (result, sent) = send_in_encrypted_room(OwnTrust::NoCrossSigning, Send::Reaction).await;
    assert!(result.is_ok(), "{result:?}");
    assert!(sent, "the reaction reached the homeserver");
}
