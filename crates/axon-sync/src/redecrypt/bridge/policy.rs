//! A private candidate only. The replay transaction decides whether any
//! decrypted content can be released, including on a repeated linked read.

use matrix_sdk::deserialized_responses::{
    AlgorithmInfo, DecryptedRoomEvent, TimelineEvent, TimelineEventKind, UnableToDecryptReason,
    VerificationLevel, VerificationState,
};
use matrix_sdk::ruma::events::room::message::{MessageType, Relation, RoomMessageEventContent};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{DeviceKeyAlgorithm, UserId};
use matrix_sdk::Room;
use matrix_sdk_base::crypto::olm::{InboundGroupSession, SenderData};
use matrix_sdk_base::crypto::store::CryptoStore;
use matrix_sdk_base::crypto::types::events::room::encrypted::{
    EncryptedEvent, RoomEventEncryptionScheme,
};
use matrix_sdk_base::crypto::types::{EventEncryptionAlgorithm, SigningKey};
use serde_json::{json, Value};

use crate::client::AccountClient;

pub(in crate::redecrypt) struct Candidate {
    pub timeline: TimelineEvent,
    pub envelope: Value,
    pub index: u32,
    pub message: Vec<u8>,
}

fn message_content(plaintext: &Value, outer: Option<&Value>) -> Option<Value> {
    let content = plaintext.get("content")?;
    if plaintext.get("type")? != "m.room.message"
        || plaintext.get("state_key").is_some()
        || plaintext.get("redacts").is_some()
        || content.get("redacts").is_some()
        || content.get("m.new_content").is_some()
        || outer.is_some_and(|r| Some(r) != content.get("m.relates_to"))
    {
        return None;
    }
    let message: RoomMessageEventContent = serde_json::from_value(content.clone()).ok()?;
    let media = match &message.msgtype {
        MessageType::Text(_) | MessageType::Notice(_) | MessageType::Emote(_) => None,
        MessageType::Image(image) => Some(&image.source),
        MessageType::Video(video) => Some(&video.source),
        MessageType::Audio(audio) => Some(&audio.source),
        MessageType::File(file) => Some(&file.source),
        _ => return None,
    };
    if let Some(source) = media {
        // Ruma permits an invalid MXC URI on deserialization.
        let uri = match source {
            MediaSource::Plain(uri) => uri,
            MediaSource::Encrypted(file) => &file.url,
        };
        if !uri.is_valid() {
            return None;
        }
    }
    // A parser may ignore an unrecognized rel_type next to a valid reply.
    // Require both the raw discriminator and the parsed relation to agree.
    match (content.get("m.relates_to"), &message.relates_to) {
        (None, None) => {}
        (Some(r), Some(Relation::Reply(_)))
            if r.get("rel_type").is_none() && r.get("event_id").is_none() => {}
        (Some(r), Some(Relation::Thread(_))) if r["rel_type"] == "m.thread" => {}
        _ => return None,
    }
    // Project only the validated message fields. Do not forward unsigned
    // edits, latest thread events, sticky markers or other envelope metadata.
    serde_json::to_value(message).ok()
}

/// An SDK store error must leave the row eligible for another sweep.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::redecrypt) enum Refusal {
    Ineligible,
    Unavailable,
}
use Refusal::{Ineligible, Unavailable};

async fn bridge_owns_session(
    room: &AccountClient<Room>,
    bridge: &UserId,
    session: &InboundGroupSession,
) -> Result<(), Refusal> {
    if session.has_been_imported()
        || session.forwarder_data.is_some()
        || session.room_id() != room.room_id()
        || session.algorithm() != &EventEncryptionAlgorithm::MegolmV1AesSha2
    {
        return Err(Ineligible);
    }
    let (owner, device_id) = match &session.sender_data {
        SenderData::UnknownDevice { .. } => return Err(Ineligible),
        SenderData::DeviceInfo { device_keys, .. } => {
            (&device_keys.user_id, &device_keys.device_id)
        }
        SenderData::SenderVerified(data)
        | SenderData::SenderUnverified(data)
        | SenderData::VerificationViolation(data) => {
            (&data.user_id, data.device_id.as_ref().ok_or(Ineligible)?)
        }
    };
    if owner != bridge {
        return Err(Ineligible);
    }
    let encryption = room.client().encryption();
    let identity = encryption
        .get_user_identity(bridge)
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Ineligible)?;
    if identity.has_verification_violation() {
        return Err(Ineligible);
    }
    let signing_key = session
        .signing_keys()
        .get(&DeviceKeyAlgorithm::Ed25519)
        .and_then(SigningKey::ed25519)
        .ok_or(Ineligible)?;
    let device = encryption
        .get_device(bridge, device_id)
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Ineligible)?;
    (device.user_id() == bridge
        && device.device_id() == device_id
        && !device.is_deleted()
        && !device.is_blacklisted()
        && device.is_cross_signed_by_owner()
        && device.curve25519_key() == Some(session.sender_key())
        && device.ed25519_key() == Some(signing_key))
    .then_some(())
    .ok_or(Ineligible)
}

pub(super) fn sender_mismatch(refused: &TimelineEvent) -> bool {
    matches!(&refused.kind, TimelineEventKind::UnableToDecrypt { utd_info, .. }
        if matches!(utd_info.reason,
            UnableToDecryptReason::SenderIdentityNotTrusted(VerificationLevel::MismatchedSender)))
}

pub(in crate::redecrypt) async fn decrypt_bridge_message(
    room: &AccountClient<Room>,
    bridge: &UserId,
    refused: &TimelineEvent,
) -> Result<Candidate, Refusal> {
    if !sender_mismatch(refused) {
        return Err(Ineligible);
    }
    // Bound the entire event including any server-side bundles before copying.
    let raw = refused.raw().json().get();
    if raw.len() > 256 * 1024 {
        return Err(Ineligible);
    }
    let envelope: Value = serde_json::from_str(raw).map_err(|_| Ineligible)?;
    if envelope["type"] != "m.room.encrypted"
        || envelope
            .get("room_id")
            .is_some_and(|id| id != room.room_id().as_str())
        || envelope.get("state_key").is_some()
        || envelope.get("redacts").is_some()
        || envelope["content"].get("redacts").is_some()
        || envelope["content"].get("m.new_content").is_some()
        || envelope["unsigned"].get("redacted_because").is_some()
    {
        return Err(Ineligible);
    }
    let mut event: EncryptedEvent = refused
        .raw()
        .deserialize_as_unchecked()
        .map_err(|_| Ineligible)?;
    let RoomEventEncryptionScheme::MegolmV1AesSha2(content) = &event.content.scheme else {
        return Err(Ineligible);
    };
    let store = room.recovery_store().ok_or(Ineligible)?;
    let session = store
        .get_inbound_group_session(room.room_id(), &content.session_id)
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Ineligible)?;
    if session.session_id() != content.session_id || event.sender == bridge {
        return Err(Ineligible);
    }
    bridge_owns_session(room, bridge, &session).await?;
    // InboundGroupSession copies an outer relation when the inner one is
    // missing. Suppress that behavior before inspecting the authenticated body.
    event.content.relates_to = None;
    event.unsigned.clear();
    let (plaintext, index) = session.decrypt(&event).await.map_err(|_| Ineligible)?;
    let body = message_content(&plaintext.into(), envelope["content"].get("m.relates_to"))
        .ok_or(Ineligible)?;
    // The SDK represents an unknown device in the verification state.
    // Room::get_encryption_info returns None for a missing Olm machine or
    // any lookup error, including store failures. We just loaded the session,
    // so keep the row retryable if the SDK cannot refresh its metadata.
    let encryption_info = room
        .get_encryption_info(session.session_id(), &event.sender)
        .await
        .ok_or(Unavailable)?;
    let AlgorithmInfo::MegolmV1AesSha2 {
        session_id,
        curve25519_key,
        sender_claimed_keys,
    } = &encryption_info.algorithm_info
    else {
        return Err(Ineligible);
    };
    // The metadata lookup reloads the session. Refuse a concurrent change
    // of creator, direct provenance or device eligibility.
    let current = store
        .get_inbound_group_session(room.room_id(), session.session_id())
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Ineligible)?;
    if encryption_info.verification_state
        != VerificationState::Unverified(VerificationLevel::MismatchedSender)
        || encryption_info.sender != event.sender
        || encryption_info.sender_device.is_some()
        || encryption_info.forwarder.is_some()
        || session_id.as_deref() != Some(session.session_id())
        || *curve25519_key != session.sender_key().to_base64()
        || sender_claimed_keys
            .get(&DeviceKeyAlgorithm::Ed25519)
            .ok_or(Ineligible)?
            != &session
                .signing_keys()
                .get(&DeviceKeyAlgorithm::Ed25519)
                .ok_or(Ineligible)?
                .to_base64()
        || current.session_id() != session.session_id()
        || current.sender_key() != session.sender_key()
        || current.signing_keys() != session.signing_keys()
    {
        return Err(Ineligible);
    }
    bridge_owns_session(room, bridge, &current).await?;
    let display = json!({
        "type": "m.room.message", "room_id": room.room_id(), "content": body,
        "sender": event.sender, "event_id": event.event_id, "origin_server_ts": event.origin_server_ts,
    });
    let timeline = TimelineEvent::from_decrypted(
        DecryptedRoomEvent {
            event: serde_json::from_value(display).map_err(|_| Ineligible)?,
            encryption_info,
            unsigned_encryption_info: None,
        },
        None,
    );
    Ok(Candidate {
        timeline,
        envelope,
        index,
        message: content.ciphertext.to_bytes(),
    })
}

#[test]
fn bridge_spike_message_allowlist() {
    let text = json!({"msgtype":"m.text", "body":"hello"});
    let message = |content: Value| json!({"type":"m.room.message","content":content});
    for kind in [
        "m.text", "m.notice", "m.emote", "m.image", "m.audio", "m.file", "m.video",
    ] {
        let content = json!({"msgtype":kind, "body":"hello", "url":"mxc://localhost/example"});
        assert_eq!(
            message_content(&message(content), None).unwrap()["msgtype"],
            kind
        );
    }
    for denied in [
        json!({"type":"m.room.redaction","content":text}),
        json!({"type":"m.reaction","content":text}),
        json!({"type":"m.call.invite","content":text}),
        json!({"type":"m.sticker","content":text}),
        json!({"type":"m.room.message","state_key":"","content":text}),
        json!({"type":"m.room.message","redacts":"$victim","content":text}),
        message(json!({"msgtype":"m.text","body":"hello","redacts":"$victim"})),
        message(json!({"msgtype":"m.key.verification.request","body":"verify"})),
        message(json!({"msgtype":"m.custom","body":"hello"})),
        message(json!({"msgtype":"m.image","body":"no source"})),
        message(json!({"msgtype":"m.file","body":"bad source","url":"https://example.org"})),
        message(json!({"msgtype":"m.text"})),
        message(json!({"msgtype":"m.text","body":"* edited","m.new_content":text})),
    ] {
        assert!(message_content(&denied, None).is_none(), "{denied}");
    }
}

#[test]
fn bridge_spike_only_authenticated_reply_and_thread_relations() {
    let mut event = json!({"type":"m.room.message","content":{"msgtype":"m.text","body":"hi"}});
    let reply = json!({"m.in_reply_to":{"event_id":"$root"}});
    assert!(message_content(&event, Some(&reply)).is_none());
    for relation in [
        reply.clone(),
        json!({"rel_type":"m.thread","event_id":"$root","m.in_reply_to":{"event_id":"$parent"}}),
    ] {
        event["content"]["m.relates_to"] = relation.clone();
        for outer in [None, Some(&relation)] {
            assert_eq!(
                message_content(&event, outer).unwrap()["m.relates_to"],
                relation
            );
        }
        assert!(message_content(
            &event,
            Some(&json!({"m.in_reply_to":{"event_id":"$other"}}))
        )
        .is_none());
    }
    for denied in [
        json!({"rel_type":"m.replace","event_id":"$root"}),
        json!({"rel_type":"m.annotation","event_id":"$root","key":"ok"}),
        json!({"rel_type":"m.reference","event_id":"$root"}),
        json!({"rel_type":"unknown","m.in_reply_to":{"event_id":"$root"}}),
        json!({"rel_type":"m.thread","event_id":"bad"}),
        json!({"m.in_reply_to":{"event_id":"bad"}}),
        Value::Null,
    ] {
        event["content"]["m.relates_to"] = denied.clone();
        assert!(message_content(&event, None).is_none(), "{denied}");
    }
}
