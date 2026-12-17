//! ADR 0147. Only unit tests can reach this module. Strict SDK refusal is
//! mandatory even when the pending row already records a sender mismatch.

use axon_core::{UtdReason, UtdReasonKind};
use axon_store::megolm_replay::{Admission, BridgeMessage, Destination};
use axon_store::{PendingUtd, Store};
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::UserId;
use matrix_sdk::Room;
use uuid::Uuid;

use super::{extract_decrypted, Attempt};
use crate::client::AccountClient;

pub(super) mod policy;

pub(super) enum Target<'a> {
    Pending(&'a PendingUtd),
    Linked(&'a str),
}

/// The only plaintext that can leave this boundary is an admitted linked
/// card. Pending recovery returns the committed row ID to the usual publisher.
pub(super) async fn admit(
    room: &AccountClient<Room>,
    store: &Store,
    account: Uuid,
    refused: &TimelineEvent,
    target: Target<'_>,
) -> Result<(Admission, Option<TimelineEvent>), &'static str> {
    let denied = (Admission::Ineligible, None);
    // Skip the selection query on ordinary SDK results. The policy also
    // checks the refusal so it can safely be called independently.
    if !policy::sender_mismatch(refused) || room.recovery_store().is_none() {
        return Ok(denied);
    }
    let room_id = room.room_id().as_str();
    let Some(bot) = store
        .room_bridge(account, room_id)
        .await
        .map_err(|e| e.diagnostic_reason())?
    else {
        return Ok(denied);
    };
    let Ok(bridge) = UserId::parse(bot) else {
        return Ok(denied);
    };
    let candidate = match policy::decrypt_bridge_message(room, &bridge, refused).await {
        Ok(candidate) => candidate,
        Err(policy::Refusal::Ineligible) => return Ok(denied),
        Err(policy::Refusal::Unavailable) => return Err("bridge_evidence_unavailable"),
    };
    let timeline = &candidate.timeline;
    let expected = match target {
        Target::Linked(id) => id,
        Target::Pending(row) => &row.event_id,
    };
    let client = room.client();
    let (Some(event_id), Some(info), Some(recipient), Some(device), Some(origin_ts)) = (
        timeline.event_id(),
        timeline.encryption_info(),
        client.user_id(),
        client.device_id(),
        candidate.envelope["origin_server_ts"].as_i64(),
    ) else {
        return Ok(denied);
    };
    if event_id.as_str() != expected {
        return Ok(denied);
    }
    let meta = crate::meta::crypto_meta(info);
    let message = BridgeMessage {
        crypto: meta.as_event_crypto(account, expected),
        recipient: recipient.as_str(),
        recipient_device: device.as_str(),
        room_id,
        bridge: bridge.as_str(),
        sender: info.sender.as_str(),
        origin_ts,
        message_index: candidate.index,
        message: &candidate.message,
    };
    let Some((content, _)) = extract_decrypted(timeline) else {
        return Ok(denied);
    };
    let destination = match target {
        Target::Linked(_) => Destination::Linked,
        Target::Pending(row) => Destination::Pending {
            row_id: row.id,
            envelope: &candidate.envelope,
            content: &content,
        },
    };
    let result = store
        .admit_bridge_message(&message, destination)
        .await
        .map_err(|e| e.diagnostic_reason())?;
    let card = (result == Admission::Linked).then_some(candidate.timeline);
    Ok((result, card))
}

pub(super) async fn recover(
    room: &AccountClient<Room>,
    store: &Store,
    account_id: Uuid,
    row: &PendingUtd,
    refused: &TimelineEvent,
) -> Option<Attempt> {
    let result = admit(room, store, account_id, refused, Target::Pending(row)).await;
    Some(match result {
        Ok((Admission::Recovered(order), _)) => Attempt::Decrypted(Some(order)),
        Ok((Admission::Duplicate | Admission::Stale, _)) => Attempt::Decrypted(None),
        Ok((Admission::Conflict, _)) => Attempt::StillUtd(UtdReason::new(UtdReasonKind::Other)),
        Ok((Admission::Ineligible, _)) => return None,
        Ok((Admission::Linked, _)) => {
            tracing::error!(%account_id, room_id = row.room_id, event_id = row.event_id,
                "unexpected linked admission during pending recovery");
            Attempt::WriteFailed
        }
        Err(reason) => {
            tracing::warn!(%account_id, room_id = row.room_id, event_id = row.event_id,
                reason, "bridge recovery failed");
            Attempt::WriteFailed
        }
    })
}
