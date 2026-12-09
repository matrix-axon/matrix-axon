//! ADR 0147 proof using the SDK client's own crypto store and public APIs.

use std::sync::{Arc, Mutex};

use axon_core::UtdReason;
use axum::{extract::State, routing::post, Json, Router};
use matrix_sdk::cross_process_lock::CrossProcessLockConfig;
use matrix_sdk::deserialized_responses::{
    DecryptedRoomEvent, TimelineEvent, VerificationLevel, VerificationState,
};
use matrix_sdk::ruma::{device_id, room_id, user_id, DeviceKeyAlgorithm, UserId};
use matrix_sdk::{Client, Room};
use matrix_sdk_base::crypto::olm::{ForwarderData, InboundGroupSession, SenderData};
use matrix_sdk_base::crypto::store::{
    types::{Changes, DeviceChanges},
    CryptoStore, MemoryStore,
};
use matrix_sdk_base::crypto::types::events::room::encrypted::{
    EncryptedEvent, RoomEventEncryptionScheme,
};
use matrix_sdk_base::crypto::types::{
    requests::AnyOutgoingRequest, DeviceKeys, EventEncryptionAlgorithm, SigningKey,
};
use matrix_sdk_base::crypto::vodozemac::megolm::{GroupSession, SessionConfig};
use matrix_sdk_base::crypto::{
    DecryptionSettings, DeviceData, OlmMachine, RoomIdentityProvider, TrustRequirement,
    UserIdentity,
};
use matrix_sdk_base::store::StoreConfig;
use serde_json::{json, Value};

use super::{backup_gate_tests::client_with_homeserver, key_arrival_tests::encrypted_event};
use crate::meta::{sender_trust, MISMATCHED_SENDER};

/// The caller selects a bridge for this account and room. The SDK has already
/// checked the event normally and returned it as a trust refusal.
async fn decrypt_bridge_message(
    room: &Room,
    store: &MemoryStore,
    bridge: &UserId,
    refused: &TimelineEvent,
) -> Option<TimelineEvent> {
    if super::utd_reason(refused) != Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER)) {
        return None;
    }

    let event: EncryptedEvent = refused.raw().deserialize_as_unchecked().ok()?;
    let RoomEventEncryptionScheme::MegolmV1AesSha2(content) = &event.content.scheme else {
        return None;
    };
    let session = store
        .get_inbound_group_session(room.room_id(), &content.session_id)
        .await
        .ok()??;
    if session.has_been_imported() || session.forwarder_data.is_some() {
        return None;
    }

    let encryption = room.client().encryption();
    let identity = encryption.get_user_identity(bridge).await.ok()??;
    if identity.has_verification_violation() {
        return None;
    }
    let session_signing_key = session
        .signing_keys()
        .get(&DeviceKeyAlgorithm::Ed25519)
        .and_then(SigningKey::ed25519)?;
    // Bind both device identity keys to the directly received session.
    // The encrypted envelope's device ID and keys are not authoritative.
    let bridge_devices = encryption.get_user_devices(bridge).await.ok()?;
    if !bridge_devices.devices().any(|device| {
        !device.is_deleted()
            && device.is_cross_signed_by_owner()
            && device.curve25519_key() == Some(session.sender_key())
            && device.ed25519_key() == Some(session_signing_key)
    }) {
        return None;
    }

    let encryption_info = room
        .get_encryption_info(&content.session_id, &event.sender)
        .await?;
    if encryption_info.verification_state
        != VerificationState::Unverified(VerificationLevel::MismatchedSender)
    {
        return None;
    }
    let (plaintext, _) = session.decrypt(&event).await.ok()?;
    if plaintext.get("type")?.as_str()? != "m.room.message" {
        return None;
    }

    Some(TimelineEvent::from_decrypted(
        DecryptedRoomEvent {
            event: serde_json::from_value(plaintext.into()).ok()?,
            encryption_info,
            unsigned_encryption_info: None,
        },
        None,
    ))
}

#[tokio::test]
async fn bridge_spike_keeps_strict_decryption_and_recovers_the_selected_bridge_message() {
    let bridge = OlmMachine::new(user_id!("@bridge:localhost"), device_id!("BRIDGE")).await;
    let room_id = room_id!("!bridged:localhost");
    let store = Arc::new(MemoryStore::new());
    let builder = Client::builder()
        .store_config(
            StoreConfig::new(CrossProcessLockConfig::SingleProcess)
                .crypto_store(Arc::clone(&store)),
        )
        .with_decryption_settings(DecryptionSettings {
            sender_device_trust_requirement: TrustRequirement::CrossSignedOrLegacy,
        });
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
    let client = client_with_homeserver(builder, app).await;
    let room = client.join_room_by_id(room_id).await.unwrap();

    let mut outbound = GroupSession::new(SessionConfig::version_1());
    let keys = bridge.identity_keys();
    let (_, upload) = bridge.upload_device_keys().await.unwrap().unwrap();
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
    store
        .save_changes(Changes {
            inbound_group_sessions: vec![session.clone()],
            devices: DeviceChanges {
                new: vec![DeviceData::try_from(&unsigned_keys).unwrap()],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();

    let raw = encrypted_event(
        room_id,
        "$bridge",
        &mut outbound,
        &keys.curve25519.to_base64(),
    );
    let raw = serde_json::from_value(raw).unwrap();
    let refused = room.decrypt_event(&raw, None).await.unwrap();
    let expected = Some(UtdReason::sender_not_trusted(MISMATCHED_SENDER));
    assert_eq!(super::utd_reason(&refused), expected);
    assert!(
        decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
            .await
            .is_none()
    );

    let initial_keys = bridge_key_query(&bridge, false).await;
    *keys_response.lock().unwrap() = initial_keys;
    let identity = client
        .encryption()
        .request_user_identity(bridge.user_id())
        .await
        .unwrap()
        .unwrap();

    let refused = room.decrypt_event(&raw, None).await.unwrap();
    assert_eq!(super::utd_reason(&refused), expected);
    assert!(
        decrypt_bridge_message(&room, &store, user_id!("@other:localhost"), &refused)
            .await
            .is_none()
    );
    let decrypted = decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
        .await
        .expect("the selected bridge now owns a cross-signed device");
    let (content, _) = super::extract_decrypted(&decrypted).unwrap();
    assert_eq!(content["body"], "encrypted fixture");
    let info = super::decrypted_encryption_info(&decrypted).unwrap();
    assert_eq!(sender_trust(&info.verification_state), MISMATCHED_SENDER);
    assert!(info.sender_device.is_none());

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
        store
            .save_changes(Changes {
                inbound_group_sessions: vec![replacement],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
                .await
                .is_some(),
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
    assert!(
        decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
            .await
            .is_none()
    );
    rotated.withdraw_verification().await.unwrap();
    assert!(
        decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
            .await
            .is_some()
    );

    keys_response.lock().unwrap()["device_keys"][bridge.user_id().as_str()] = json!({});
    client
        .encryption()
        .request_user_identity(bridge.user_id())
        .await
        .unwrap()
        .unwrap();
    assert!(
        decrypt_bridge_message(&room, &store, bridge.user_id(), &refused)
            .await
            .is_none()
    );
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
