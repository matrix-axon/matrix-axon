//! ADR 0147 proof using the SDK client's encrypted SQLite store and public APIs.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axon_core::{UtdReason, UtdReasonKind};
use axum::{extract::State, routing::post, Json, Router};
use matrix_sdk::ruma::{device_id, room_id, user_id};
use matrix_sdk::{Client, ClientBuilder, SqliteCryptoStore, SqliteStoreConfig, WeakClient};
use matrix_sdk_base::crypto::olm::{ForwarderData, InboundGroupSession, SenderData};
use matrix_sdk_base::crypto::store::{
    types::{Changes, DeviceChanges},
    CryptoStore,
};
use matrix_sdk_base::crypto::types::{
    requests::AnyOutgoingRequest, DeviceKeys, EventEncryptionAlgorithm,
};
use matrix_sdk_base::crypto::vodozemac::megolm::{GroupSession, SessionConfig};
use matrix_sdk_base::crypto::{
    DecryptionSettings, DeviceData, OlmMachine, RoomIdentityProvider, TrustRequirement,
    UserIdentity,
};
use serde_json::{json, Value};

use super::{
    backup_gate_tests::{client_with_homeserver, homeserver_builder, restore_test_session},
    bridge::policy::{decrypt_bridge_message, Refusal},
    key_arrival_tests::encrypted_event,
};
use crate::client::{build_account_client, sqlite_config, AccountClient};
use crate::meta::{sender_trust, MISMATCHED_SENDER};

mod replay;

fn strict_builder() -> ClientBuilder {
    Client::builder().with_decryption_settings(DecryptionSettings {
        sender_device_trust_requirement: TrustRequirement::CrossSignedOrLegacy,
    })
}

async fn persistent_client(config: &SqliteStoreConfig, app: Router) -> AccountClient {
    let builder = homeserver_builder(strict_builder(), app).await;
    let client = build_account_client(builder, config, crate::megolm_replay::deny_all())
        .await
        .unwrap();
    restore_test_session(&client).await;
    client
}

/// SDK tasks can temporarily hold client or crypto store handles after the
/// fixture drops its own. Wait for the owners to go away before reopening.
async fn wait_for_store_shutdown(client: WeakClient, store: Option<Weak<SqliteCryptoStore>>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while client.strong_count() != 0 || store.as_ref().is_some_and(|s| s.strong_count() != 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("previous client or crypto store still open");
}

#[tokio::test]
async fn bridge_spike_keeps_strict_decryption_and_recovers_the_selected_bridge_message() {
    exercise_bridge(Scenario::Policy).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_spike_replay_across_linked_reads_history_and_live_retries() {
    exercise_bridge(Scenario::Replay).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_spike_pending_recovery_rechecks_key_selection_and_device() {
    exercise_bridge(Scenario::Pending).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_spike_live_and_history_share_admission_and_replay_protection() {
    exercise_bridge(Scenario::Ingest).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_spike_linked_reader_requires_explicit_admission_before_history() {
    exercise_bridge(Scenario::Linked).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_spike_trust_and_selection_changes_recover_ghost_messages() {
    exercise_bridge(Scenario::Retry).await;
}

enum Scenario {
    Retry,
    Linked,
    Ingest,
    Policy,
    Replay,
    Pending,
}

async fn direct_session(
    owner: &OlmMachine,
    room_id: &matrix_sdk::ruma::RoomId,
) -> (GroupSession, InboundGroupSession, DeviceKeys) {
    let outbound = GroupSession::new(SessionConfig::version_1());
    let keys = owner.identity_keys();
    let (_, upload) = owner.upload_device_keys().await.unwrap().unwrap();
    let unsigned_keys: DeviceKeys = upload.device_keys.unwrap().deserialize_as().unwrap();
    let session = InboundGroupSession::new(
        keys.curve25519,
        keys.ed25519,
        room_id,
        &outbound.session_key(),
        SenderData::device_info(unsigned_keys.clone()),
        None,
        EventEncryptionAlgorithm::MegolmV1AesSha2,
        None,
        false,
    )
    .unwrap();
    (outbound, session, unsigned_keys)
}

async fn install_session(
    client: &AccountClient,
    session: InboundGroupSession,
    unsigned_keys: &DeviceKeys,
) {
    client
        .crypto_store_for_test()
        .save_changes(Changes {
            inbound_group_sessions: vec![session],
            devices: DeviceChanges {
                new: vec![DeviceData::try_from(unsigned_keys).unwrap()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
}

async fn exercise_bridge(scenario: Scenario) {
    let bridge = OlmMachine::new(user_id!("@bridge:localhost"), device_id!("BRIDGE")).await;
    let room_id = room_id!("!bridged:localhost");
    let dir = tempfile::tempdir().unwrap();
    let passphrase = uuid::Uuid::new_v4().to_string();
    let config = sqlite_config(dir.path(), &passphrase);
    let keys_response = Arc::new(Mutex::new(json!({})));
    let app = Router::new()
        .route(
            "/_matrix/client/v3/keys/query",
            post(|State(keys): State<Arc<Mutex<Value>>>| async move {
                Json(keys.lock().unwrap().clone())
            }),
        )
        .route(
            "/_matrix/client/v3/keys/upload",
            post(|| async { Json(json!({"one_time_key_counts": {}})) }),
        )
        .route(
            "/_matrix/client/v3/keys/device_signing/upload",
            post(|| async { Json(json!({})) }),
        )
        .route(
            "/_matrix/client/v3/keys/signatures/upload",
            post(|| async { Json(json!({"failures": {}})) }),
        )
        .fallback(move || async move { Json(json!({ "room_id": room_id })) })
        .with_state(Arc::clone(&keys_response));
    let (mut outbound, session, unsigned_keys) = direct_session(&bridge, room_id).await;
    let sender_key = session.sender_key().to_base64();
    let envelope = encrypted_event(room_id, "$bridge", &mut outbound, &sender_key);
    let served = Arc::new(Mutex::new(envelope.clone()));
    let app = if matches!(scenario, Scenario::Linked) {
        let answer = Arc::clone(&served);
        app.route(
            "/_matrix/client/v3/rooms/{room_id}/event/{event_id}",
            axum::routing::get(move || async move { Json(answer.lock().unwrap().clone()) }),
        )
    } else if matches!(scenario, Scenario::Ingest) {
        let history = encrypted_event(room_id, "$history", &mut outbound, &sender_key);
        let mut replay = envelope.clone();
        replay["event_id"] = json!("$replay");
        app.fallback_service(super::sdk_replay::server(
            room_id,
            vec![envelope.clone()],
            vec![envelope.clone(), history, replay],
        ))
    } else {
        app
    };
    let raw = serde_json::from_value(envelope.clone()).unwrap();
    let expected = Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER));

    // Seed the account using the SDK builder that released versions used.
    let old_client = client_with_homeserver(
        strict_builder()
            .sqlite_store_with_config_and_cache_path(config.clone(), None::<&std::path::Path>),
        app.clone(),
    )
    .await;
    let old_key = old_client
        .encryption()
        .get_own_device()
        .await
        .unwrap()
        .unwrap()
        .curve25519_key()
        .unwrap();
    old_client
        .state_store()
        .set_custom_value(b"bridge-test", vec![1])
        .await
        .unwrap();
    let old_client_ref = old_client.downgrade();
    drop(old_client);
    wait_for_store_shutdown(old_client_ref, None).await;

    let db = if !matches!(scenario, Scenario::Policy) {
        Some(replay::recipient(&app, &config).await)
    } else {
        None
    };
    let client = if let Some((client, _, _)) = &db {
        client.clone()
    } else {
        persistent_client(&config, app.clone()).await
    };
    assert_eq!(
        client
            .encryption()
            .get_own_device()
            .await
            .unwrap()
            .unwrap()
            .curve25519_key(),
        Some(old_key)
    );
    assert_eq!(
        client
            .state_store()
            .get_custom_value(b"bridge-test")
            .await
            .unwrap(),
        Some(vec![1])
    );
    client.join_room_by_id(room_id).await.unwrap();
    let room = client.room(room_id).unwrap();
    let missing_key = room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(
        super::utd_reason(&missing_key),
        Some(UtdReason::new(UtdReasonKind::MissingKey))
    );
    assert!(matches!(
        decrypt_bridge_message(&room, bridge.user_id(), &missing_key).await,
        Err(Refusal::Ineligible)
    ));

    let sign_device = async || {
        let initial_keys = bridge_key_query(&bridge, false).await;
        *keys_response.lock().unwrap() = initial_keys;
        client
            .encryption()
            .request_user_identity(bridge.user_id())
            .await
            .unwrap()
            .unwrap()
    };
    if matches!(scenario, Scenario::Pending) {
        let (_, store, account) = db.unwrap();
        sign_device().await;
        Box::pin(replay::late_key(
            &client, &room, &bridge, &envelope, session, store, account,
        ))
        .await;
        return;
    }

    // This page was decrypted just before the key reached the store.
    let delayed = if matches!(scenario, Scenario::Ingest) {
        let packet = encrypted_event(room_id, "$delayed", &mut outbound, &sender_key);
        let page = super::sdk_replay::decrypt_packet(&room, packet).await;
        assert_eq!(
            super::utd_reason(&page),
            Some(UtdReason::new(UtdReasonKind::MissingKey))
        );
        Some(page)
    } else {
        None
    };

    // The SDK must see a key received on the very same store instance.
    install_session(&client, session.clone(), &unsigned_keys).await;

    let refused = room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(super::utd_reason(&refused), expected);
    assert!(matches!(
        decrypt_bridge_message(&room, bridge.user_id(), &refused).await,
        Err(Refusal::Ineligible)
    ));

    if matches!(scenario, Scenario::Retry) {
        let (_, store, account) = db.unwrap();
        let second = encrypted_event(room_id, "$selection", &mut outbound, &sender_key);
        Box::pin(replay::trust_changes(
            &client,
            &room,
            store,
            account,
            [&envelope, &second],
            bridge.user_id(),
            sign_device(),
        ))
        .await;
        return;
    }

    let identity = sign_device().await;

    let refused = room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(super::utd_reason(&refused), expected);
    assert!(matches!(
        decrypt_bridge_message(&room, user_id!("@other:localhost"), &refused).await,
        Err(Refusal::Ineligible)
    ));
    let decrypted = decrypt_bridge_message(&room, bridge.user_id(), &refused)
        .await
        .expect("the selected bridge now owns a cross-signed device");
    let (content, _) = super::extract_decrypted(&decrypted.timeline).unwrap();
    assert_eq!(content["body"], "encrypted fixture");
    let info = super::decrypted_encryption_info(&decrypted.timeline).unwrap();
    assert_eq!(sender_trust(&info.verification_state), MISMATCHED_SENDER);
    assert!(info.sender_device.is_none());

    if let Some((_, store, account)) = db {
        if matches!(scenario, Scenario::Linked) {
            // A second, ordinary SDK session belongs to the claimed sender.
            let native =
                OlmMachine::new(user_id!("@unknown:localhost"), device_id!("NATIVE")).await;
            let (native_outbound, native_session, device) = direct_session(&native, room_id).await;
            install_session(&client, native_session, &device).await;
            let response = bridge_key_query(&native, false).await;
            *keys_response.lock().unwrap() = response;
            client
                .encryption()
                .request_user_identity(native.user_id())
                .await
                .unwrap()
                .unwrap();
            Box::pin(replay::linked(
                &client,
                &room,
                bridge.user_id(),
                &served,
                (&mut outbound, native_outbound),
                store,
                account,
            ))
            .await;
            return;
        }
        if let Some(delayed) = delayed {
            Box::pin(replay::ingest(
                &client,
                &room,
                bridge.user_id(),
                &mut outbound,
                delayed,
                store,
                account,
            ))
            .await;
            return;
        }
        Box::pin(replay::exercise(
            &client,
            &room,
            bridge.user_id(),
            &decrypted.envelope,
            &mut outbound,
            store,
            account,
        ))
        .await;
        return;
    }

    // The same ciphertext has no usable session in a second receiving account.
    let other_dir = tempfile::tempdir().unwrap();
    let other_client =
        persistent_client(&sqlite_config(other_dir.path(), &passphrase), app.clone()).await;
    other_client.join_room_by_id(room_id).await.unwrap();
    let other_room = other_client.room(room_id).unwrap();
    // Identical Matrix IDs in two installations must never suffice for
    // ingestion to borrow a different client's store. Keep this weak handle
    // through shutdown and reopening below.
    let account = uuid::Uuid::new_v4();
    let ingestion = client.for_ingestion(account);
    assert!(ingestion.upgrade(account, &other_room).is_none());
    assert!(ingestion.upgrade(uuid::Uuid::new_v4(), &room).is_none());
    assert!(Arc::ptr_eq(
        ingestion
            .upgrade(account, &room)
            .unwrap()
            .crypto_store_for_test(),
        client.crypto_store_for_test()
    ));
    let other_result = other_room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(
        super::utd_reason(&other_result),
        Some(UtdReason::new(UtdReasonKind::MissingKey))
    );
    assert!(other_room
        .crypto_store_for_test()
        .get_inbound_group_session(room_id, session.session_id())
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        decrypt_bridge_message(&other_room, bridge.user_id(), &refused).await,
        Err(Refusal::Ineligible)
    ));
    drop((other_room, other_client));

    let imported = InboundGroupSession::from_export(&session.export().await).unwrap();
    // Vary the forwarding metadata independently of the import flag so both
    // checks are tested even if the SDK normally sets both on forwarded keys.
    let mut forwarded = session.clone();
    let forwarder = SenderData::sender_unverified(
        user_id!("@forwarder:localhost"),
        device_id!("FORWARDER"),
        identity.master_key().get_first_key().unwrap(),
    );
    forwarded.forwarder_data = Some(ForwarderData::try_from(&forwarder).unwrap());
    assert!(!forwarded.has_been_imported());
    for (provenance, replacement, allowed) in [
        ("imported", imported, false),
        ("forwarded", forwarded, false),
        ("direct", session, true),
    ] {
        client
            .crypto_store_for_test()
            .save_changes(Changes {
                inbound_group_sessions: vec![replacement],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            decrypt_bridge_message(&room, bridge.user_id(), &refused)
                .await
                .is_ok(),
            allowed,
            "unexpected recovery decision for {provenance} session"
        );
    }

    let encryption = client.encryption();
    encryption.bootstrap_cross_signing(None).await.unwrap();
    let own = room.user_identity(client.user_id().unwrap()).await.unwrap();
    let UserIdentity::Own(own) = own else {
        panic!("expected the client's own identity");
    };
    own.verify().await.unwrap();
    let peer = room.user_identity(bridge.user_id()).await.unwrap();
    let UserIdentity::Other(peer) = peer else {
        panic!("expected the bridge identity");
    };
    let signed = peer.verify().await.unwrap();
    let (_, signed_master) = signed.signed_keys[bridge.user_id()].iter().next().unwrap();
    keys_response.lock().unwrap()["master_keys"][bridge.user_id().as_str()] =
        serde_json::from_str(signed_master.get()).unwrap();
    assert!(encryption
        .request_user_identity(bridge.user_id())
        .await
        .unwrap()
        .unwrap()
        .is_verified());

    let rotated_keys = bridge_key_query(&bridge, true).await;
    *keys_response.lock().unwrap() = rotated_keys;
    let rotated = encryption
        .request_user_identity(bridge.user_id())
        .await
        .unwrap()
        .unwrap();
    assert!(rotated.has_verification_violation());
    assert!(encryption
        .get_device(bridge.user_id(), bridge.device_id())
        .await
        .unwrap()
        .unwrap()
        .is_cross_signed_by_owner());
    assert!(matches!(
        decrypt_bridge_message(&room, bridge.user_id(), &refused).await,
        Err(Refusal::Ineligible)
    ));
    rotated.withdraw_verification().await.unwrap();
    assert!(decrypt_bridge_message(&room, bridge.user_id(), &refused)
        .await
        .is_ok());

    // Rebuild the client from its encrypted stores without seeding the keys
    // again. Both the SDK and the bridge proof must see the persisted evidence.
    let client_ref = client.downgrade();
    let store_ref = Arc::downgrade(client.crypto_store_for_test());
    drop((room, client, encryption, rotated, peer, own, identity));
    wait_for_store_shutdown(client_ref, Some(store_ref)).await;
    let wrong_config = sqlite_config(dir.path(), &uuid::Uuid::new_v4().to_string());
    assert!(SqliteCryptoStore::open_with_config(&wrong_config)
        .await
        .is_err());
    let client = persistent_client(&config, app).await;
    client.join_room_by_id(room_id).await.unwrap();
    let room = client.room(room_id).unwrap();
    assert!(ingestion.upgrade(account, &room).is_none());
    let refused = room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(super::utd_reason(&refused), expected);
    assert!(decrypt_bridge_message(&room, bridge.user_id(), &refused)
        .await
        .is_ok());

    keys_response.lock().unwrap()["device_keys"][bridge.user_id().as_str()] = json!({});
    client
        .encryption()
        .request_user_identity(bridge.user_id())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        decrypt_bridge_message(&room, bridge.user_id(), &refused).await,
        Err(Refusal::Ineligible)
    ));
}

async fn bridge_key_query(bridge: &OlmMachine, reset: bool) -> Value {
    let bootstrap = bridge.bootstrap_cross_signing(reset).await.unwrap();
    let upload = bootstrap.upload_keys_req.unwrap();
    let AnyOutgoingRequest::KeysUpload(upload) = upload.request() else {
        panic!("expected signed bridge device keys");
    };
    let signing = bootstrap.upload_signing_keys_req;
    json!({
        "device_keys": { bridge.user_id(): { bridge.device_id(): upload.device_keys } },
        "master_keys": { bridge.user_id(): signing.master_key },
        "self_signing_keys": { bridge.user_id(): signing.self_signing_key },
    })
}
