//! Bounded repair of room state from the SDK cache and resolved redaction
//! events. A stored redaction alone is not proof it may be applied.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::time::Duration;

use axon_store::{
    RoomStateRedaction, RoomStateUpsert, UnappliedStateRedaction, STATE_REDACTION_PAGE_SIZE,
};
use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState;
use matrix_sdk::ruma::canonical_json::{redact, CanonicalJsonObject, RedactedBecause};
use matrix_sdk::ruma::events::room::power_levels::{RoomPowerLevels, RoomPowerLevelsEventContent};
use matrix_sdk::ruma::room_version_rules::{RedactionRules, RoomVersionRules};
use matrix_sdk::ruma::{events::AnySyncStateEvent, OwnedRoomId, RoomId, UserId};
use matrix_sdk::store::RoomLoadSettings;
use matrix_sdk::store::StateStoreExt;
use matrix_sdk::{Client, RoomInfo, RoomState};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    mark_room_state_changes, parse_raw_json, state_redaction_evidence, PersistContext,
};

/// Singleton state types covered by redaction hints and repair.
/// Never request a member list or enumerate state keys.
pub(crate) const STATE_TYPES: &[&str] = &[
    "m.room.canonical_alias",
    "m.room.create",
    "m.room.join_rules",
    "m.room.encryption",
    "m.room.power_levels",
    "m.room.server_acl",
    "m.room.history_visibility",
    "m.room.guest_access",
    "m.room.name",
    "m.room.topic",
    "m.room.avatar",
    "m.room.tombstone",
    "m.room.pinned_events",
];

/// Guest access and server ACL are requested by supplementary sync (ADR 0126).
/// Repair checks the stored tuple for these types when the SDK cache has no copy.
const SUPPLEMENTARY_STATE_TYPES: &[&str] = &["m.room.guest_access", "m.room.server_acl"];
// Keyed space links and image packs can also arrive only through supplementary
// sync. Repair their stored forms without enumerating the SDK's state keys.
const KEYED_STATE_TYPES: &[&str] = &[
    "m.space.child",
    "m.space.parent",
    axon_core::image_pack::ROOM_PACK_TYPES[0],
    axon_core::image_pack::ROOM_PACK_TYPES[1],
];

/// The last redaction tried: its target's event type and state key, then its
/// own arrival. One tuple can have many redactions, and any may be refused.
type RepairCursor = (String, String, i64);

// A continuation must not restart an already drained scan. Otherwise a
// room with many keyed tuples and many redactions could keep itself queued
// forever.
#[derive(Clone, Copy)]
enum Visit {
    Singletons,
    Keyed,
    Resume,
}

#[derive(Default)]
struct RepairProgress {
    /// Every stored tuple the repair covers, singletons included.
    keyed: Option<RepairCursor>,
    members: Option<i64>,
}

pub(crate) async fn watch(
    client: Client,
    ctx: PersistContext,
    mut hints: mpsc::Receiver<OwnedRoomId>,
    cancel: CancellationToken,
) {
    let mut tick = crate::room_sweep::interval();
    let mut sweep = crate::room_sweep::RoomSweep::new();
    let mut pending = BTreeMap::<OwnedRoomId, RepairProgress>::new();
    let mut last_resumed = None;
    // Each tick advances the room sweep and gives one pending room another
    // page in round-robin order, even when hints keep arriving.
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tick.tick() => {},
        }
        let Some(page) = sweep
            .page(&ctx.store, ctx.account_id, &cancel, "state_redaction", true)
            .await
        else {
            return;
        };
        let mut rooms: HashMap<_, _> = page
            .into_iter()
            .map(|(room, keyed)| {
                (
                    room,
                    if keyed {
                        Visit::Keyed
                    } else {
                        Visit::Singletons
                    },
                )
            })
            .collect();
        // Live hints can precede the next room-page probe.
        rooms.extend(
            take_hints(&mut hints)
                .into_iter()
                .map(|room| (room, Visit::Keyed)),
        );
        let next = last_resumed
            .as_ref()
            .and_then(|last| {
                pending
                    .range::<OwnedRoomId, _>((Bound::Excluded(last), Bound::Unbounded))
                    .next()
            })
            .or_else(|| pending.first_key_value());
        if let Some((room, _)) = next {
            rooms.entry(room.clone()).or_insert(Visit::Resume);
            last_resumed = Some(room.clone());
        }
        for (room_id, visit) in rooms {
            if cancel.is_cancelled() {
                return;
            }
            let mut after = pending.remove(&room_id).unwrap_or_default();
            let outcome = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(2), reconcile_joined_room(&ctx, &client, &room_id, visit, &mut after)) => result,
            };
            if after.keyed.is_some() || after.members.is_some() {
                pending.insert(room_id.clone(), after);
            }
            if outcome.is_err() {
                tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, "state redaction repair timed out; sweep will retry");
            }
        }
    }
}

async fn reconcile_joined_room(
    ctx: &PersistContext,
    client: &Client,
    room_id: &OwnedRoomId,
    visit: Visit,
    after: &mut RepairProgress,
) {
    let fresh = matches!(visit, Visit::Keyed);
    let check_keyed = fresh || after.keyed.is_some();
    let check_members = fresh || after.members.is_some();
    let state = match client.get_room(room_id) {
        Some(room) => Some(room.state()),
        // Keyed repair can use durable SDK membership even without a
        // live room. Ordinary sweep entries need no extra cache lookup.
        None if check_keyed || check_members => stored_room_info(client, room_id)
            .await
            .map(|info| info.state()),
        None => None,
    };
    match state {
        Some(RoomState::Joined) => {
            reconcile_room(ctx, client, room_id, check_keyed, &mut after.keyed).await;
            if fresh && after.members.is_some() {
                // A live redaction can be newer than the saved cursor. Check
                // the newest page without losing progress on older targets.
                reconcile_member_redactions(ctx, client, room_id, &mut None).await;
            }
            if check_members {
                reconcile_member_redactions(ctx, client, room_id, &mut after.members).await;
            }
        }
        Some(_) => *after = RepairProgress::default(),
        // The SDK has no membership evidence yet. Keep the cursor for a retry.
        None => {}
    }
}

async fn stored_room_info(client: &Client, room_id: &OwnedRoomId) -> Option<RoomInfo> {
    client
        .state_store()
        .get_room_infos(&RoomLoadSettings::One(room_id.clone()))
        .await
        .ok()?
        .into_iter()
        .next()
}

/// Stop at the room budget, preserving the channel's tail for the next tick.
fn take_hints(hints: &mut mpsc::Receiver<OwnedRoomId>) -> HashSet<OwnedRoomId> {
    use crate::room_sweep::HintRead;
    crate::room_sweep::take_hints(|| match hints.try_recv() {
        Ok(room) => HintRead::Room(room),
        Err(mpsc::error::TryRecvError::Empty) => HintRead::Empty,
        Err(mpsc::error::TryRecvError::Disconnected) => HintRead::Closed,
    })
    .rooms
}

/// Ordinary message redactions need no SDK singleton reads. A failed filter
/// conservatively queues a hint. A hint alone never authorizes redaction.
pub(crate) async fn queue_redaction_hint(ctx: &PersistContext, room_id: &RoomId, target: &str) {
    let matched = tokio::time::timeout(
        Duration::from_secs(2),
        ctx.store.is_state_reconciliation_target(
            ctx.account_id,
            room_id.as_str(),
            target,
            STATE_TYPES,
        ),
    )
    .await;
    match matched {
        Ok(Ok(false)) => return,
        Ok(Ok(true)) => {}
        _ => {
            tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, "state redaction hint filter failed; queuing conservative hint")
        }
    }
    let _ = ctx.state_redaction_tx.try_send(room_id.to_owned());
}

/// Normally hydrated state is already persisted. Read only that singleton to
/// detect the SDK pruning it without redispatch before the Axon write finished.
/// This also closes redaction-before-state ordering when the target filter saw
/// no current row yet, without filling the queue during ordinary initial sync.
pub(crate) async fn queue_state_hint(
    ctx: &PersistContext,
    client: &Client,
    room_id: &RoomId,
    event_type: &str,
    event_id: &str,
) {
    match tokio::time::timeout(
        Duration::from_secs(2),
        cached_state(ctx, client, room_id, event_type, ""),
    )
    .await
    {
        Ok(Cached::Redacted(ev, _)) if ev.event_id().as_str() == event_id => {
            let _ = ctx.state_redaction_tx.try_send(room_id.to_owned());
        }
        Err(_) => {
            tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, event_type, "SDK cached state hint check timed out; sweep will retry")
        }
        _ => {}
    }
}

/// What the SDK cache holds for one state tuple.
enum Cached {
    /// The SDK never stored this state.
    Missing,
    /// A form repair cannot use: original, oversized, undecodable, or a
    /// failed read.
    Unusable,
    /// The SDK's redacted form.
    Redacted(Box<AnySyncStateEvent>, serde_json::Value),
}

async fn cached_state(
    ctx: &PersistContext,
    client: &Client,
    room_id: &RoomId,
    event_type: &str,
    state_key: &str,
) -> Cached {
    let raw = match client
        .state_store()
        .get_state_event(room_id, event_type.into(), state_key)
        .await
    {
        Ok(Some(RawAnySyncOrStrippedState::Sync(raw))) => raw,
        Ok(None) => return Cached::Missing,
        Ok(Some(RawAnySyncOrStrippedState::Stripped(_))) => return Cached::Unusable,
        Err(_) => {
            tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, event_type, "SDK cached state read failed");
            return Cached::Unusable;
        }
    };
    // Bound our decode before allocating a second JSON representation.
    if raw.json().get().len() > 131072 {
        tracing::debug!(account_id = %ctx.account_id, room_id = %room_id, event_type, "SDK cached state exceeds reconciliation budget");
        return Cached::Unusable;
    }
    let Ok(ev) = raw.deserialize() else {
        return Cached::Unusable;
    };
    if !ev.is_redacted() {
        return Cached::Unusable;
    }
    match parse_raw_json(raw.json().get(), ctx.account_id, "cached redacted state") {
        Some(value) => Cached::Redacted(Box::new(ev), value),
        None => Cached::Unusable,
    }
}

/// Redact Axon's stored tuples of `event_types` when a stored redaction event
/// targets one and the SDK cache may lack its current form (ADR 0126).
/// The supplementary connection does not redeliver a target on redaction.
/// This is what the SDK store does to the state it holds: ruma's `redact`
/// under the room's version rules, with the same trust in a synced redaction.
async fn reconcile_stored_state(
    ctx: &PersistContext,
    client: &Client,
    room_id: &OwnedRoomId,
    event_types: &[&str],
    after: &mut Option<RepairCursor>,
) {
    let candidates = match ctx
        .store
        .unapplied_room_state_redactions(
            ctx.account_id,
            room_id.as_str(),
            event_types,
            after
                .as_ref()
                .map(|(kind, key, arrival)| (kind.as_str(), key.as_str(), *arrival)),
        )
        .await
    {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(account_id = %ctx.account_id, %room_id, reason = error.diagnostic_reason(), "stored state redaction read failed; sweep will retry");
            return;
        }
    };
    if candidates.is_empty() {
        *after = None;
        return;
    }
    let more = candidates.len() == STATE_REDACTION_PAGE_SIZE;
    let Some(info) = stored_room_info(client, room_id).await else {
        tracing::debug!(account_id = %ctx.account_id, %room_id, "no SDK room info for stored state redaction; sweep will retry");
        return;
    };
    let rules = info.room_version_rules_or_default();
    let levels = power_levels(client, room_id, &info, &rules).await;
    for candidate in candidates {
        // Advance before the write so a locked tuple cannot starve the tail.
        // Unapplied tuples are eligible again when the next sweep wraps.
        *after = Some((
            candidate.event_type.clone(),
            candidate.state_key.clone(),
            candidate.arrival,
        ));
        apply_stored(ctx, room_id, candidate, &rules, levels.as_ref(), false).await;
    }
    if !more {
        *after = None;
    }
}

/// The SDK can prune a membership without dispatching it again. Follow
/// stored redactions on both hints and sweeps (including after restart)
/// and consult only the specific targeted SDK key.
async fn reconcile_member_redactions(
    ctx: &PersistContext,
    client: &Client,
    room_id: &OwnedRoomId,
    after: &mut Option<i64>,
) {
    let candidates = match ctx
        .store
        .unapplied_member_redactions(ctx.account_id, room_id.as_str(), *after)
        .await
    {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(account_id = %ctx.account_id, %room_id, reason = error.diagnostic_reason(), "member redaction read failed; sweep will retry");
            return;
        }
    };
    let more = candidates.len() == STATE_REDACTION_PAGE_SIZE;
    if candidates.iter().all(|m| m.state.is_none()) {
        *after = candidates.last().filter(|_| more).map(|m| m.arrival);
        return;
    }
    let Some(info) = stored_room_info(client, room_id).await else {
        return;
    };
    let rules = info.room_version_rules_or_default();
    let levels = power_levels(client, room_id, &info, &rules).await;
    for member in candidates {
        // A blocked or unauthorized target cannot starve later repairs.
        *after = Some(member.arrival);
        let Some(s) = member.state else { continue };
        if let Cached::Redacted(ev, value) =
            cached_state(ctx, client, room_id, &s.event_type, &s.state_key).await
        {
            if ev.event_id().as_str() == s.event_id && ev.state_key() == s.state_key {
                apply(ctx, room_id, &s.event_type, &ev, &value).await;
                continue;
            }
        }
        apply_stored(ctx, room_id, s, &rules, levels.as_ref(), member.proven).await;
    }
    if !more {
        *after = None;
    }
}

async fn apply_stored(
    ctx: &PersistContext,
    room_id: &OwnedRoomId,
    candidate: UnappliedStateRedaction,
    rules: &RoomVersionRules,
    levels: Option<&RoomPowerLevels>,
    proven: bool,
) {
    let event_type = candidate.event_type.clone();
    if !proven && !redaction_authorized(&candidate.redaction, &candidate.sender, levels) {
        tracing::debug!(account_id = %ctx.account_id, %room_id, event_type, "stored redaction is not authorized; left unapplied");
        return;
    }
    if let Some((ev, value)) = redact_stored(candidate, &rules.redaction) {
        apply(ctx, room_id, &event_type, &ev, &value).await;
    } else {
        tracing::debug!(account_id = %ctx.account_id, %room_id, event_type, "stored state or its redaction is not redactable JSON");
    }
}

/// The room's current power levels from the SDK cache, which the primary
/// connection keeps, as the SDK's own `Room::power_levels` computes them.
async fn power_levels(
    client: &Client,
    room_id: &RoomId,
    info: &RoomInfo,
    rules: &RoomVersionRules,
) -> Option<RoomPowerLevels> {
    let raw = client
        .state_store()
        .get_state_event_static::<RoomPowerLevelsEventContent>(room_id)
        .await
        .ok()??;
    let content = raw.deserialize().ok()?;
    Some(content.power_levels(&rules.authorization, info.creators()?))
}

/// Whether a client may apply `redaction` to state that `target_sender` sent.
/// Delivery is not authorization: from room version 3, a homeserver accepts
/// any redaction and applies it only once it confirms that the redaction's
/// sender may redact others' events or is on the target sender's server. This
/// is that check, against the room's current power levels; without them only
/// a same-server redaction applies.
fn redaction_authorized(
    redaction: &serde_json::Value,
    target_sender: &str,
    power_levels: Option<&RoomPowerLevels>,
) -> bool {
    let Some(sender) = redaction
        .get("sender")
        .and_then(serde_json::Value::as_str)
        .and_then(|sender| <&UserId>::try_from(sender).ok())
    else {
        return false;
    };
    <&UserId>::try_from(target_sender)
        .is_ok_and(|target| target.server_name() == sender.server_name())
        || power_levels.is_some_and(|levels| levels.user_can_redact_event_of_other(sender))
}

fn redact_stored(
    candidate: UnappliedStateRedaction,
    rules: &RedactionRules,
) -> Option<(AnySyncStateEvent, serde_json::Value)> {
    let event = serde_json::json!({
        "type": candidate.event_type,
        "state_key": candidate.state_key,
        "event_id": candidate.event_id,
        "sender": candidate.sender,
        "origin_server_ts": candidate.origin_ts,
        "content": candidate.content?,
    });
    let event: CanonicalJsonObject = serde_json::from_value(event).ok()?;
    let because: CanonicalJsonObject = serde_json::from_value(candidate.redaction).ok()?;
    let redacted = redact(event, rules, Some(RedactedBecause::from_json(because))).ok()?;
    let value = serde_json::to_value(redacted).ok()?;
    let ev = serde_json::from_value::<AnySyncStateEvent>(value.clone()).ok()?;
    Some((ev, value))
}

async fn reconcile_room(
    ctx: &PersistContext,
    client: &Client,
    room_id: &OwnedRoomId,
    check_keyed: bool,
    after: &mut Option<RepairCursor>,
) {
    // Pins can come from an explicit SDK room subscription as well as
    // supplementary sync. A cached SDK event can predate the current tuple,
    // so also check the persisted pins directly after applying SDK evidence.
    // Keep pins in the periodic sweep as well as the hint path so a redaction
    // seen before its pin state arrives can still be repaired.
    let mut stored_types = vec!["m.room.pinned_events"];
    for event_type in STATE_TYPES {
        match cached_state(ctx, client, room_id, event_type, "").await {
            Cached::Redacted(ev, value) => apply(ctx, room_id, event_type, &ev, &value).await,
            Cached::Missing if SUPPLEMENTARY_STATE_TYPES.contains(event_type) => {
                stored_types.push(*event_type);
            }
            Cached::Missing | Cached::Unusable => {}
        }
    }
    // Singleton repairs run ahead of bounded keyed-state paging on every
    // pass. A singleton hint may arrive after this room's keyed cursor moved.
    reconcile_stored_state(ctx, client, room_id, &stored_types, &mut None).await;
    // That pass reads one page. The paged scan covers the singletons too, so
    // a page of redactions that may not be applied cannot hide a later one.
    if check_keyed {
        stored_types.extend_from_slice(KEYED_STATE_TYPES);
        reconcile_stored_state(ctx, client, room_id, &stored_types, after).await;
    } else {
        *after = None;
    }
}

/// Mirror one redacted form into the current tuple, if it still is current.
async fn apply(
    ctx: &PersistContext,
    room_id: &OwnedRoomId,
    event_type: &str,
    ev: &AnySyncStateEvent,
    value: &serde_json::Value,
) {
    let RoomStateRedaction::Redacted { event_id } = state_redaction_evidence(ev, value) else {
        return;
    };
    let state = RoomStateUpsert {
        account_id: ctx.account_id,
        room_id: room_id.as_str(),
        event_type,
        state_key: ev.state_key(),
        event_id: ev.event_id().as_str(),
        sender: ev.sender().as_str(),
        origin_ts: i64::try_from(u64::from(ev.origin_server_ts().0)).unwrap_or(i64::MAX),
        content: value.get("content").cloned(),
    };
    match ctx
        .store
        .reconcile_redacted_room_state(&state, event_id)
        .await
    {
        Ok(true) => {
            tracing::debug!(account_id = %ctx.account_id, room_id = %room_id, event_type, event_id = %ev.event_id(), "reconciled redacted room state");
            // A redacted membership can no longer verify a space parent claim.
            mark_room_state_changes(ctx, room_id, &state, true, event_type == "m.room.member")
                .await;
        }
        Ok(false) => {}
        Err(_) => {
            tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, event_type, "redacted state persistence failed; sweep will retry")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use matrix_sdk::ruma::{events::AnySyncStateEvent, serde::Raw};
    use matrix_sdk::{RoomInfo, StateChanges};
    use serde_json::json;
    use uuid::Uuid;

    #[test]
    fn redactions_apply_from_the_same_server_or_with_power_to_redact_others() {
        use matrix_sdk::ruma::events::room::power_levels::RoomPowerLevelsSource;
        use matrix_sdk::ruma::room_version_rules::AuthorizationRules;
        let redaction = |sender: &str| json!({"type": "m.room.redaction", "sender": sender});
        let levels = RoomPowerLevels::new(
            RoomPowerLevelsSource::Original(
                serde_json::from_value(json!({"redact": 50, "users": {
                    "@mod:other.example": 50, "@helper:other.example": 49}}))
                .unwrap(),
            ),
            &AuthorizationRules::V11,
            Vec::new(),
        );
        let target = "@admin:example.org";
        assert!(redaction_authorized(
            &redaction("@admin:example.org"),
            target,
            None
        ));
        assert!(redaction_authorized(
            &redaction("@other:example.org"),
            target,
            None
        ));
        assert!(!redaction_authorized(
            &redaction("@mod:other.example"),
            target,
            None
        ));
        assert!(redaction_authorized(
            &redaction("@mod:other.example"),
            target,
            Some(&levels)
        ));
        assert!(!redaction_authorized(
            &redaction("@helper:other.example"),
            target,
            Some(&levels)
        ));
        assert!(!redaction_authorized(
            &redaction("not a user"),
            target,
            Some(&levels)
        ));
        assert!(!redaction_authorized(&json!({}), target, Some(&levels)));
    }

    /// Repair announces `metadata` only if it covers every metadata type.
    #[test]
    fn repair_covers_every_metadata_type() {
        for event_type in axon_core::room_details::METADATA_STATE_TYPES {
            assert!(STATE_TYPES.contains(&event_type), "{event_type}");
        }
    }

    async fn repair_fixture() -> (
        PersistContext,
        Client,
        OwnedRoomId,
        mpsc::Receiver<OwnedRoomId>,
    ) {
        let store = axon_store::Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let account = store
            .upsert_account(
                &format!("@supplementary-redaction-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        let client = Client::builder()
            .homeserver_url("http://127.0.0.1:1")
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .build()
            .await
            .unwrap();
        let room_id: OwnedRoomId = "!supplementary:localhost".parse().unwrap();
        let mut changes = StateChanges::default();
        changes.add_room(RoomInfo::new(&room_id, RoomState::Joined));
        client.state_store().save_changes(&changes).await.unwrap();
        let (state_redaction_tx, state_redaction_rx) = mpsc::channel(32);
        let (live_tx, _) = tokio::sync::broadcast::channel(8);
        let room_details =
            crate::room_details::RoomDetailsChanges::new(account.account_id, live_tx.clone());
        let ctx = PersistContext {
            ingestion: crate::client::IngestionClient::sdk_only(&client, account.account_id),
            store,
            account_id: account.account_id,
            live_tx,
            index: None,
            local_user_id: std::sync::Arc::from(account.user_id.as_str()),
            purge_on_leave: false,
            state_redaction_tx,
            room_details,
            gaps: None,
        };
        (ctx, client, room_id, state_redaction_rx)
    }

    async fn store_redaction(
        ctx: &PersistContext,
        room: &RoomId,
        event_id: &str,
        target: &str,
        sender: &str,
    ) -> serde_json::Value {
        let raw = json!({"type":"m.room.redaction","event_id":event_id,"sender":sender,
            "origin_server_ts":11,"redacts":target,"content":{"redacts":target}});
        ctx.store
            .upsert_event(&axon_store::NewEvent {
                event_id,
                room_id: room.as_str(),
                account_id: ctx.account_id,
                sender,
                origin_ts: 11,
                event_type: "m.room.redaction",
                content: Some(raw["content"].clone()),
                raw_event: raw.clone(),
                megolm_session_id: None,
                redacts: Some(target),
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        raw
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn snapshot_only_redaction_is_sticky_and_only_winning_sync_changes_notify() {
        let (ctx, client, room, mut hints) = repair_fixture().await;
        let peer = "@peer:localhost";
        let target = "$snapshot:localhost";
        let avatar = "mxc://localhost/snapshot";
        let account = ctx.account_id;
        let local = ctx.local_user_id.as_ref();
        let store = &ctx.store;
        sqlx_core::query::query("INSERT INTO room_summaries (account_id, room_id, last_activity_ts, last_event_id, last_event_row_id, last_activity_is_content) VALUES ($1, $2, 1, '$fixture', 1, false)")
            .bind(account).bind(room.as_str()).execute(store.pool()).await.unwrap();
        store
            .upsert_room_state_for_local_user(
                &RoomStateUpsert {
                    account_id: account,
                    room_id: room.as_str(),
                    event_type: "m.room.member",
                    state_key: local,
                    event_id: "$local",
                    sender: local,
                    origin_ts: 1,
                    content: Some(json!({"membership":"join"})),
                },
                Some(local),
            )
            .await
            .unwrap();
        let epoch = store
            .joined_epoch(account, room.as_str())
            .await
            .unwrap()
            .unwrap();
        let outcome = axon_store::DetailOutcome::Members {
            ttl_ms: 3_600_000,
            rows: vec![axon_store::SnapshotMember {
                state_key: peer.into(),
                sender: Some(peer.into()),
                event_id: target.into(),
                origin_ts: 10,
                membership: "join".into(),
                redacted: false,
                display_name: Some("Profile".into()),
                avatar_url: Some(avatar.into()),
            }],
        };
        let record = || {
            store.record_room_detail(
                account,
                room.as_str(),
                epoch,
                axon_store::DetailKind::Members,
                "",
                &outcome,
            )
        };
        assert_eq!(record().await.unwrap(), axon_store::DetailWrite::Changed);
        assert!(store
            .room_state_authorizes_avatar(account, avatar)
            .await
            .unwrap());
        store_redaction(&ctx, &room, "$redaction:localhost", target, peer).await;
        queue_redaction_hint(&ctx, &room, target).await;
        assert_eq!(hints.try_recv().unwrap(), room);
        reconcile_joined_room(
            &ctx,
            &client,
            &room,
            Visit::Keyed,
            &mut RepairProgress::default(),
        )
        .await;
        let notified = || {
            ctx.room_details
                .take_pending()
                .get(room.as_str())
                .is_some_and(|sources| sources.contains(&axon_core::RoomDetailSource::Members))
        };
        assert!(notified());
        assert_eq!(record().await.unwrap(), axon_store::DetailWrite::Unchanged);
        assert!(!store
            .room_state_authorizes_avatar(account, avatar)
            .await
            .unwrap());
        assert!(store
            .member_listing(account, room.as_str())
            .await
            .unwrap()
            .members
            .iter()
            .all(|m| m.display_name.is_none()));
        for (ts, expected) in [(9, false), (10, false), (11, true), (11, false)] {
            let value = json!({"type":"m.room.member", "state_key":peer, "sender":peer,
                "event_id":format!("$sync{ts}:localhost"), "origin_server_ts":ts,
                "content":{"membership":"join", "displayname":"Synced"}});
            crate::engine::persist_room_state_value(
                serde_json::from_value(value.clone()).unwrap(),
                &value,
                &room,
                &client,
                &ctx,
            )
            .await;
            assert_eq!(notified(), expected, "event timestamp {ts}");
            let listing = store.member_listing(account, room.as_str()).await.unwrap();
            assert_eq!(
                listing.members.iter().any(|m| m.display_name.is_some()),
                ts > 10
            );
        }
        store.delete_account_row(account).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn late_member_redaction_repairs_the_page_without_state_redispatch() {
        let (ctx, client, room, mut hints) = repair_fixture().await;
        let member = "@alice:localhost";
        let target = "$member:localhost";
        let value = json!({"type":"m.room.member", "state_key":member, "sender":member,
            "event_id":target, "origin_server_ts":10, "content":{"membership":"join",
            "displayname":"Sensitive", "avatar_url":"mxc://localhost/private"}});
        let raw: Raw<AnySyncStateEvent> = Raw::from_json_string(value.to_string()).unwrap();
        let mut changes = StateChanges::default();
        changes.add_state_event(&room, raw.deserialize().unwrap(), raw.clone());
        client.state_store().save_changes(&changes).await.unwrap();
        crate::engine::persist_room_state_value(
            raw.deserialize().unwrap(),
            &value,
            &room,
            &client,
            &ctx,
        )
        .await;
        ctx.room_details.take_pending();
        let page = || ctx.store.member_listing(ctx.account_id, room.as_str());
        assert_eq!(
            page().await.unwrap().members[0].display_name.as_deref(),
            Some("Sensitive")
        );

        // No local moderator evidence. Only the SDK's exact redacted tuple
        // authorizes this cross-server redaction.
        let redaction = store_redaction(&ctx, &room, "$remove:other", target, "@mod:other").await;
        let mut changes = StateChanges::default();
        changes.add_redaction(
            &room,
            target.try_into().unwrap(),
            Raw::from_json_string(redaction.to_string()).unwrap(),
        );
        client.state_store().save_changes(&changes).await.unwrap();
        queue_redaction_hint(&ctx, &room, target).await;
        let hinted = hints.try_recv().unwrap();
        reconcile_joined_room(
            &ctx,
            &client,
            &hinted,
            Visit::Keyed,
            &mut RepairProgress::default(),
        )
        .await;
        let rows = page().await.unwrap().members;
        assert_eq!(rows[0].membership, "join");
        assert_eq!(rows[0].display_name, None);
        assert_eq!(rows[0].avatar_url, None);
        let row = ctx
            .store
            .room_state(ctx.account_id, room.as_str(), "m.room.member", member)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.redacted, Some(true));
        assert_eq!(row.content, Some(json!({"membership":"join"})));
        assert!(ctx.room_details.take_pending()[room.as_str()]
            .contains(&axon_core::RoomDetailSource::Members));

        // Neither replay nor a repeat hint may restore the profile.
        crate::engine::persist_room_state_value(
            raw.deserialize().unwrap(),
            &value,
            &room,
            &client,
            &ctx,
        )
        .await;
        queue_redaction_hint(&ctx, &room, target).await;
        assert!(hints.is_empty());
        assert!(ctx.room_details.take_pending().is_empty());
        assert_eq!(page().await.unwrap().members[0].display_name, None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn missed_member_hint_recovers_past_unrelated_redactions_and_ignores_replacements() {
        let (ctx, client, room, _) = repair_fixture().await;
        let state = RoomStateUpsert {
            account_id: ctx.account_id,
            room_id: room.as_str(),
            event_type: "m.room.member",
            state_key: "@alice:localhost",
            event_id: "$old",
            sender: "@alice:localhost",
            origin_ts: 10,
            content: Some(json!({"membership":"join","displayname":"Alice"})),
        };
        // Redaction before state, no live hint, no SDK copy of this tuple.
        store_redaction(&ctx, &room, "$authorized", state.event_id, state.sender).await;
        ctx.store.upsert_room_state(&state).await.unwrap();
        store_redaction(&ctx, &room, "$unauthorized", state.event_id, "@x:other").await;
        for i in 1..STATE_REDACTION_PAGE_SIZE {
            store_redaction(
                &ctx,
                &room,
                &format!("$other-{i}"),
                "$message",
                state.sender,
            )
            .await;
        }
        let sweep = ctx
            .store
            .state_reconciliation_rooms(ctx.account_id, "", true)
            .await
            .unwrap();
        assert!(sweep.contains(&(room.to_string(), true)));
        let mut progress = RepairProgress::default();
        reconcile_joined_room(&ctx, &client, &room, Visit::Keyed, &mut progress).await;
        assert!(progress.members.is_some());
        assert!(ctx.room_details.take_pending().is_empty());
        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut progress).await;
        assert!(progress.members.is_none());
        // A pending link page alone must not restart member history.
        progress.keyed = Some(("m.space.child".into(), "!cursor:localhost".into(), 0));
        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut progress).await;
        assert!(progress.members.is_none() && progress.keyed.is_none());
        assert!(ctx.room_details.take_pending()[room.as_str()]
            .contains(&axon_core::RoomDetailSource::Members));
        let page = || ctx.store.member_listing(ctx.account_id, room.as_str());
        assert_eq!(page().await.unwrap().members[0].display_name, None);
        ctx.store
            .upsert_room_state(&RoomStateUpsert {
                event_id: "$new",
                origin_ts: 12,
                ..state
            })
            .await
            .unwrap();
        reconcile_joined_room(&ctx, &client, &room, Visit::Keyed, &mut progress).await;
        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut progress).await;
        assert_eq!(
            page().await.unwrap().members[0].display_name.as_deref(),
            Some("Alice")
        );
        assert!(ctx.room_details.take_pending().is_empty());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn stored_space_repair_resumes_past_a_timeout_and_unauthorized_prefix() {
        let (ctx, client, room, _) = repair_fixture().await;
        assert!(client.get_room(&room).is_none());
        let last = STATE_REDACTION_PAGE_SIZE;
        let key = |i| format!("!child-{i:03}:localhost");
        for i in 0..=last {
            let target = format!("$child-{i}:localhost");
            ctx.store
                .upsert_room_state(&RoomStateUpsert {
                    account_id: ctx.account_id,
                    room_id: room.as_str(),
                    event_type: "m.space.child",
                    state_key: &key(i),
                    event_id: &target,
                    sender: "@alice:localhost",
                    origin_ts: 10,
                    content: Some(json!({"via": ["localhost"]})),
                })
                .await
                .unwrap();
            let event_id = format!("$redaction-{i}:localhost");
            let sender = if i == 0 || i == last {
                "@alice:localhost"
            } else {
                "@foreign:example.org"
            };
            store_redaction(&ctx, &room, &event_id, &target, sender).await;
        }
        let mut lock = ctx.store.pool().begin().await.unwrap();
        sqlx_core::query::query(
            "SELECT 1 FROM room_state WHERE account_id = $1 AND room_id = $2
                                AND event_type = 'm.space.child' AND state_key = $3 FOR UPDATE",
        )
        .bind(ctx.account_id)
        .bind(room.as_str())
        .bind(key(0))
        .execute(&mut *lock)
        .await
        .unwrap();
        let mut after = RepairProgress::default();
        assert!(tokio::time::timeout(
            Duration::from_millis(250),
            reconcile_joined_room(&ctx, &client, &room, Visit::Keyed, &mut after)
        )
        .await
        .is_err());
        let at = |after: &RepairProgress| {
            let (kind, key, _) = after.keyed.clone().unwrap();
            (kind, key)
        };
        assert_eq!(at(&after), ("m.space.child".into(), key(0)));
        lock.rollback().await.unwrap();

        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut after).await;
        assert_eq!(at(&after), ("m.space.child".into(), key(last)));
        for (i, redacted) in [(0, None), (1, None), (last, Some(true))] {
            let state = ctx
                .store
                .room_state(ctx.account_id, room.as_str(), "m.space.child", &key(i))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.redacted, redacted, "link {i}");
        }
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [axon_core::RoomDetailSource::SpaceGraph].into()
        );

        let mut after = after.keyed;
        reconcile_room(&ctx, &client, &room, true, &mut after).await;
        assert!(after.is_none());
        reconcile_room(&ctx, &client, &room, true, &mut after).await;
        assert_eq!(
            ctx.store
                .room_state(ctx.account_id, room.as_str(), "m.space.child", &key(0))
                .await
                .unwrap()
                .unwrap()
                .redacted,
            Some(true)
        );
    }

    /// A redaction that may not be applied must not hide a later one of the
    /// same event, on one page or past the end of it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_refused_redaction_does_not_hide_a_later_one() {
        let (ctx, client, room, _) = repair_fixture().await;
        let tuples = [
            (
                "m.room.guest_access",
                "",
                "$guest",
                STATE_REDACTION_PAGE_SIZE,
            ),
            ("m.room.image_pack", "stickers", "$pack", 1),
        ];
        for (event_type, state_key, target, refused) in tuples {
            ctx.store
                .upsert_room_state(&RoomStateUpsert {
                    account_id: ctx.account_id,
                    room_id: room.as_str(),
                    event_type,
                    state_key,
                    event_id: target,
                    sender: "@alice:localhost",
                    origin_ts: 10,
                    content: Some(json!({"images": {}})),
                })
                .await
                .unwrap();
            for i in 0..refused {
                let id = format!("{target}-refused-{i}");
                store_redaction(&ctx, &room, &id, target, "@foreign:example.org").await;
            }
            let id = format!("{target}-applied");
            store_redaction(&ctx, &room, &id, target, "@alice:localhost").await;
        }
        let redacted_by = || async {
            let mut found = Vec::new();
            for (event_type, state_key, ..) in tuples {
                let row = ctx
                    .store
                    .room_state(ctx.account_id, room.as_str(), event_type, state_key)
                    .await
                    .unwrap()
                    .unwrap();
                found.push(row.redaction_event_id);
            }
            found
        };

        // The first page holds only refused redactions of the first tuple.
        let mut after = RepairProgress::default();
        reconcile_joined_room(&ctx, &client, &room, Visit::Keyed, &mut after).await;
        assert_eq!(redacted_by().await, [None, None]);
        assert!(ctx.room_details.take_pending().is_empty());

        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut after).await;
        assert!(after.keyed.is_none());
        assert_eq!(
            redacted_by().await,
            [
                Some("$guest-applied".to_owned()),
                Some("$pack-applied".to_owned())
            ]
        );
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [
                axon_core::RoomDetailSource::Metadata,
                axon_core::RoomDetailSource::ImagePacks,
            ]
            .into()
        );
        ctx.store.delete_account_row(ctx.account_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn missing_sdk_membership_preserves_a_pending_cursor() {
        let (ctx, client, _, _) = repair_fixture().await;
        let room = "!missing:localhost".parse().unwrap();
        let cursor = ("m.space.child".to_owned(), "!child:localhost".to_owned(), 7);
        let mut after = RepairProgress {
            keyed: Some(cursor.clone()),
            members: Some(23),
        };

        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut after).await;
        assert_eq!(after.keyed, Some(cursor));
        assert_eq!(after.members, Some(23));

        let mut changes = StateChanges::default();
        changes.add_room(RoomInfo::new(&room, RoomState::Left));
        client.state_store().save_changes(&changes).await.unwrap();

        reconcile_joined_room(&ctx, &client, &room, Visit::Resume, &mut after).await;
        assert_eq!(after.keyed, None);
        assert_eq!(after.members, None);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn singleton_hint_repairs_state_ahead_of_a_paused_space_link_cursor() {
        let (ctx, client, room, mut hints) = repair_fixture().await;
        let event_id = "$stored-acl:localhost";
        let redaction_id = "$acl-redaction:localhost";
        let event_type = "m.room.server_acl";
        let state = RoomStateUpsert {
            account_id: ctx.account_id,
            room_id: room.as_str(),
            event_type,
            state_key: "",
            event_id,
            sender: "@alice:localhost",
            origin_ts: 10,
            content: Some(json!({"allow":["*"],"deny":["blocked.example"]})),
        };
        ctx.store.upsert_room_state(&state).await.unwrap();
        assert!(matches!(
            cached_state(&ctx, &client, &room, event_type, "").await,
            Cached::Missing
        ));

        let content = json!({"redacts": event_id});
        ctx.store
            .upsert_event(&axon_store::NewEvent {
                event_id: redaction_id,
                room_id: room.as_str(),
                account_id: ctx.account_id,
                sender: state.sender,
                origin_ts: 11,
                event_type: "m.room.redaction",
                content: Some(content.clone()),
                raw_event: json!({"type":"m.room.redaction","event_id":redaction_id,
                "sender":state.sender,"origin_server_ts":11,"redacts":event_id,"content":content}),
                megolm_session_id: None,
                redacts: Some(event_id),
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        queue_redaction_hint(&ctx, &room, event_id).await;
        assert_eq!(hints.try_recv().unwrap(), room);
        let mut after = Some((
            "m.space.child".to_owned(),
            "!cursor:localhost".to_owned(),
            0,
        ));
        reconcile_room(&ctx, &client, &room, true, &mut after).await;

        let row = ctx
            .store
            .room_state(ctx.account_id, room.as_str(), event_type, "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.redacted, Some(true));
        assert_eq!(row.content, Some(json!({})));
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [axon_core::RoomDetailSource::Metadata].into()
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn graph_invalidation_uses_stored_space_state_when_the_sdk_room_is_absent() {
        let (ctx, client, room, _) = repair_fixture().await;
        assert!(client.get_room(&room).is_none());
        let persist = |kind, key, event_id, content| {
            let value = json!({"type":kind,"state_key":key,"event_id":event_id,
                "sender":"@alice:localhost","origin_server_ts":10,"content":content});
            let ev: AnySyncStateEvent = serde_json::from_value(value.clone()).unwrap();
            let (ctx, client, room) = (&ctx, &client, &room);
            async move {
                crate::engine::persist_room_state_value(ev, &value, room, client, ctx).await;
            }
        };
        use axon_core::RoomDetailSource::{Members, Metadata, SpaceGraph};
        // Creation state can arrive while a membership write is in flight.
        persist(
            "m.room.member",
            "@alice:localhost",
            "$early-member",
            json!({"membership":"join"}),
        )
        .await;
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [SpaceGraph, Members].into()
        );
        persist(
            "m.room.create",
            "",
            "$space",
            json!({"type":"m.space","room_version":"11"}),
        )
        .await;
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [Metadata, SpaceGraph, Members].into()
        );
        let levels = json!({"users":{"@alice:localhost":0},"state_default":50});
        persist("m.room.power_levels", "", "$demotion", levels.clone()).await;
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [Metadata, SpaceGraph, Members].into()
        );
        persist("m.room.power_levels", "", "$demotion", levels).await;
        assert!(ctx.room_details.take_pending().is_empty());
        persist(
            "m.room.member",
            "@alice:localhost",
            "$departure",
            json!({"membership":"leave"}),
        )
        .await;
        assert_eq!(
            ctx.room_details.take_pending()[room.as_str()],
            [SpaceGraph, Members].into()
        );
        persist(
            "m.room.member",
            "@alice:localhost",
            "$departure",
            json!({"membership":"leave"}),
        )
        .await;
        assert!(ctx.room_details.take_pending().is_empty());
    }

    /// A synced redaction must prune supplementary state even if the SDK
    /// cache is missing it or holds a superseded event (ADR 0126).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn supplementary_state_is_redacted_with_missing_or_stale_sdk_state() {
        let (ctx, client, room_id, mut state_redaction_rx) = repair_fixture().await;
        let (store, room_details) = (&ctx.store, &ctx.room_details);
        // The supplementary transport's projection; the SDK never sees these.
        for (event_type, state_key, event_id, content) in [
            (
                "m.room.guest_access",
                "",
                "$guest:localhost",
                json!({"guest_access": "can_join"}),
            ),
            (
                "m.room.server_acl",
                "",
                "$acl:localhost",
                json!({"allow": ["*"], "deny": ["evil.example"], "allow_ip_literals": false}),
            ),
            (
                "m.room.pinned_events",
                "",
                "$pins:localhost",
                json!({"pinned": ["$message:localhost"]}),
            ),
            (
                "m.space.child",
                "!child:localhost",
                "$child:localhost",
                json!({"via":["localhost"]}),
            ),
            (
                "m.space.parent",
                "!parent:localhost",
                "$parent:localhost",
                json!({"via":["localhost"],"canonical":true}),
            ),
            (
                "m.room.image_pack",
                "stickers",
                "$pack:localhost",
                json!({"images":{"wave":{"url":"mxc://localhost/wave"}}}),
            ),
            (
                "im.ponies.room_emotes",
                "legacy",
                "$legacy-pack:localhost",
                json!({"images":{"wave":{"url":"mxc://localhost/wave"}}}),
            ),
        ] {
            let value = json!({"type": event_type, "state_key": state_key, "event_id": event_id,
                "sender": "@alice:localhost", "origin_server_ts": 10, "content": content});
            let ev: AnySyncStateEvent = serde_json::from_value(value.clone()).unwrap();
            crate::engine::persist_room_state_value(ev, &value, &room_id, &client, &ctx).await;
            assert!(client
                .state_store()
                .get_state_event(&room_id, event_type.into(), state_key)
                .await
                .unwrap()
                .is_none());
        }
        let sources = [
            axon_core::RoomDetailSource::Metadata,
            axon_core::RoomDetailSource::SpaceGraph,
            axon_core::RoomDetailSource::Pinned,
            axon_core::RoomDetailSource::ImagePacks,
        ];
        assert_eq!(
            room_details.take_pending()[room_id.as_str()],
            sources.into()
        );
        // Nothing to repair before a redaction is stored.
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        assert!(room_details.take_pending().is_empty());
        // A previous explicit subscription left older pins in the SDK cache.
        let older_pins = json!({"type":"m.room.pinned_events", "state_key":"",
            "event_id":"$older-pins:localhost", "sender":"@alice:localhost",
            "origin_server_ts":9, "content":{"pinned":[]}});
        let raw: Raw<AnySyncStateEvent> = Raw::from_json_string(older_pins.to_string()).unwrap();
        let mut changes = StateChanges::default();
        changes.add_state_event(&room_id, raw.deserialize().unwrap(), raw);
        client.state_store().save_changes(&changes).await.unwrap();
        // The primary connection persists the timeline redactions.
        for (redaction_id, target) in [
            ("$redact-guest:localhost", "$guest:localhost"),
            ("$redact-acl:localhost", "$acl:localhost"),
            ("$redact-pins:localhost", "$pins:localhost"),
            ("$redact-child:localhost", "$child:localhost"),
            ("$redact-parent:localhost", "$parent:localhost"),
            ("$redact-pack:localhost", "$pack:localhost"),
            ("$redact-legacy-pack:localhost", "$legacy-pack:localhost"),
        ] {
            let raw = json!({"type": "m.room.redaction", "event_id": redaction_id,
                "sender": "@alice:localhost", "origin_server_ts": 11, "redacts": target,
                "content": {"redacts": target}});
            store
                .upsert_event(&axon_store::NewEvent {
                    event_id: redaction_id,
                    room_id: room_id.as_str(),
                    account_id: ctx.account_id,
                    sender: "@alice:localhost",
                    origin_ts: 11,
                    event_type: "m.room.redaction",
                    content: Some(raw["content"].clone()),
                    raw_event: raw,
                    megolm_session_id: None,
                    redacts: Some(target),
                    relates_to: None,
                    decrypted_body_text: None,
                })
                .await
                .unwrap();
            queue_redaction_hint(&ctx, &room_id, target).await;
            assert_eq!(state_redaction_rx.try_recv().unwrap(), room_id);
        }
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        for (event_type, state_key, event_id, redaction_id) in [
            (
                "m.room.guest_access",
                "",
                "$guest:localhost",
                "$redact-guest:localhost",
            ),
            (
                "m.room.server_acl",
                "",
                "$acl:localhost",
                "$redact-acl:localhost",
            ),
            (
                "m.room.pinned_events",
                "",
                "$pins:localhost",
                "$redact-pins:localhost",
            ),
            (
                "m.space.child",
                "!child:localhost",
                "$child:localhost",
                "$redact-child:localhost",
            ),
            (
                "m.space.parent",
                "!parent:localhost",
                "$parent:localhost",
                "$redact-parent:localhost",
            ),
            (
                "m.room.image_pack",
                "stickers",
                "$pack:localhost",
                "$redact-pack:localhost",
            ),
            (
                "im.ponies.room_emotes",
                "legacy",
                "$legacy-pack:localhost",
                "$redact-legacy-pack:localhost",
            ),
        ] {
            let row = store
                .room_state(ctx.account_id, room_id.as_str(), event_type, state_key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.event_id, event_id);
            assert_eq!(row.redacted, Some(true), "{event_type}");
            assert_eq!(row.redaction_event_id.as_deref(), Some(redaction_id));
            assert_eq!(row.content, Some(json!({})), "{event_type} is pruned");
        }
        assert_eq!(
            room_details.take_pending()[room_id.as_str()],
            sources.into()
        );
        // Applied once; the next sweep finds nothing left to apply.
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        assert!(room_details.take_pending().is_empty());
        // A replacement is not touched by its predecessor's redaction.
        let value = json!({"type": "m.room.server_acl", "state_key": "", "event_id": "$acl2:localhost",
            "sender": "@alice:localhost", "origin_server_ts": 20,
            "content": {"allow": ["*"], "deny": []}});
        let ev: AnySyncStateEvent = serde_json::from_value(value.clone()).unwrap();
        crate::engine::persist_room_state_value(ev, &value, &room_id, &client, &ctx).await;
        room_details.take_pending();
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        let row = store
            .room_state(ctx.account_id, room_id.as_str(), "m.room.server_acl", "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (row.event_id.as_str(), row.redacted, row.content),
            (
                "$acl2:localhost",
                None,
                Some(json!({"allow": ["*"], "deny": []}))
            )
        );
        assert!(room_details.take_pending().is_empty());
        // A homeserver delivers redactions it has not applied. One from
        // another server, with no power to redact others' events, is not
        // applied here either.
        let raw = json!({"type": "m.room.redaction", "event_id": "$bogus:elsewhere.example",
            "sender": "@evil:elsewhere.example", "origin_server_ts": 21,
            "redacts": "$acl2:localhost", "content": {"redacts": "$acl2:localhost"}});
        store
            .upsert_event(&axon_store::NewEvent {
                event_id: "$bogus:elsewhere.example",
                room_id: room_id.as_str(),
                account_id: ctx.account_id,
                sender: "@evil:elsewhere.example",
                origin_ts: 21,
                event_type: "m.room.redaction",
                content: Some(raw["content"].clone()),
                raw_event: raw,
                megolm_session_id: None,
                redacts: Some("$acl2:localhost"),
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        let row = store
            .room_state(ctx.account_id, room_id.as_str(), "m.room.server_acl", "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (row.redacted, row.content),
            (None, Some(json!({"allow": ["*"], "deny": []}))),
            "an unauthorized redaction was applied"
        );
        assert!(room_details.take_pending().is_empty());
        store.delete_account_row(ctx.account_id).await.unwrap();
    }

    #[test]
    fn hint_burst_preserves_tail_and_coalesces_duplicates() {
        let (tx, mut rx) = mpsc::channel(32);
        let rooms: Vec<OwnedRoomId> = (0..8)
            .map(|i| format!("!hint-{i}:localhost").parse().unwrap())
            .collect();
        for room in [
            &rooms[0], &rooms[0], &rooms[1], &rooms[2], &rooms[3], &rooms[4], &rooms[5], &rooms[6],
            &rooms[7],
        ] {
            tx.try_send(room.clone()).unwrap();
        }
        assert_eq!(take_hints(&mut rx), rooms[..4].iter().cloned().collect());
        assert_eq!(rx.len(), 4);
        assert_eq!(take_hints(&mut rx), rooms[4..].iter().cloned().collect());
        assert!(rx.is_empty());
    }

    #[test]
    fn missing_marker_never_asserts_original_content() {
        for content in [json!({}), json!({"ban": 50})] {
            let raw = json!({"type":"m.room.power_levels", "state_key":"",
                "event_id":"$state:localhost", "sender":"@alice:localhost",
                "origin_server_ts":10, "content":content});
            let ev: AnySyncStateEvent = serde_json::from_value(raw.clone()).unwrap();
            assert!(matches!(
                state_redaction_evidence(&ev, &raw),
                RoomStateRedaction::Unknown
            ));
        }
    }

    /// Exercise the consumer against an actual SDK state store and PostgreSQL,
    /// without redispatching the state event after the SDK applies a redaction.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn sdk_pruned_cache_repairs_shared_state_without_state_redispatch() {
        let store = axon_store::Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let account = store
            .upsert_account(
                &format!("@sdk-redaction-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        let client = Client::builder()
            .homeserver_url("http://127.0.0.1:1")
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .build()
            .await
            .unwrap();
        let room_id: OwnedRoomId = "!sdk-cache:localhost".parse().unwrap();
        let raw_value = json!({"type":"m.room.power_levels", "state_key":"",
            "event_id":"$state:localhost", "sender":"@alice:localhost",
            "origin_server_ts":10, "content":{"ban":50,"invite":99}});
        let raw: Raw<AnySyncStateEvent> = Raw::from_json_string(raw_value.to_string()).unwrap();
        let ev = raw.deserialize().unwrap();
        let mut changes = StateChanges::default();
        changes.add_room(RoomInfo::new(&room_id, RoomState::Joined));
        changes.add_state_event(&room_id, ev, raw);
        client.state_store().save_changes(&changes).await.unwrap();
        let state = RoomStateUpsert {
            account_id: account.account_id,
            room_id: room_id.as_str(),
            event_type: "m.room.power_levels",
            state_key: "",
            event_id: "$state:localhost",
            sender: "@alice:localhost",
            origin_ts: 10,
            content: Some(raw_value["content"].clone()),
        };
        store.upsert_room_state(&state).await.unwrap();
        let (state_redaction_tx, mut state_redaction_rx) = mpsc::channel(32);
        let (live_tx, _) = tokio::sync::broadcast::channel(8);
        let room_details =
            crate::room_details::RoomDetailsChanges::new(account.account_id, live_tx.clone());
        let ctx = PersistContext {
            ingestion: crate::client::IngestionClient::sdk_only(&client, account.account_id),
            store: store.clone(),
            account_id: account.account_id,
            live_tx,
            index: None,
            local_user_id: std::sync::Arc::from(account.user_id.as_str()),
            purge_on_leave: false,
            state_redaction_tx,
            room_details: room_details.clone(),
            gaps: None,
        };
        // Ordinary message redactions and normal initial state do not enqueue
        // a full room scan. A current singleton target does enqueue one.
        queue_redaction_hint(&ctx, &room_id, "$message:localhost").await;
        queue_state_hint(
            &ctx,
            &client,
            &room_id,
            "m.room.power_levels",
            state.event_id,
        )
        .await;
        assert!(state_redaction_rx.is_empty());
        queue_redaction_hint(&ctx, &room_id, state.event_id).await;
        assert_eq!(state_redaction_rx.try_recv().unwrap(), room_id);
        // A marker-free form does not overwrite or certify existing content.
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        assert_eq!(
            store
                .room_state(
                    account.account_id,
                    room_id.as_str(),
                    "m.room.power_levels",
                    ""
                )
                .await
                .unwrap()
                .unwrap()
                .redacted,
            None
        );
        assert!(room_details.take_pending().is_empty());
        let mut changes = StateChanges::default();
        changes.add_redaction(
            &room_id,
            "$state:localhost".try_into().unwrap(),
            Raw::from_json_string(
                json!({"type":"m.room.redaction", "event_id":"$redaction:localhost",
                "sender":"@alice:localhost", "origin_server_ts":11,
                "redacts":"$state:localhost", "content":{}})
                .to_string(),
            )
            .unwrap(),
        );
        client.state_store().save_changes(&changes).await.unwrap();
        // If filtering ran before the Axon tuple existed, the later original
        // state write detects the already-pruned SDK cache and queues recovery.
        queue_state_hint(
            &ctx,
            &client,
            &room_id,
            "m.room.power_levels",
            state.event_id,
        )
        .await;
        assert_eq!(state_redaction_rx.try_recv().unwrap(), room_id);
        queue_state_hint(
            &ctx,
            &client,
            &room_id,
            "m.room.power_levels",
            "$newer:localhost",
        )
        .await;
        assert!(state_redaction_rx.is_empty());
        // This is the worker's actual consumer; no persist_room_state_event call.
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        let row = store
            .room_state(
                account.account_id,
                room_id.as_str(),
                "m.room.power_levels",
                "",
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.redacted, Some(true));
        assert_eq!(
            row.redaction_event_id.as_deref(),
            Some("$redaction:localhost")
        );
        assert_eq!(row.content.as_ref().unwrap()["ban"], 50);
        let raw = client
            .state_store()
            .get_state_event(&room_id, "m.room.power_levels".into(), "")
            .await
            .unwrap()
            .unwrap();
        let RawAnySyncOrStrippedState::Sync(raw) = raw else {
            panic!("sync form")
        };
        let sdk_value: serde_json::Value = serde_json::from_str(raw.json().get()).unwrap();
        assert_eq!(row.content, Some(sdk_value["content"].clone()));
        // Applied redaction evidence is a metadata change (ADR 0126).
        assert_eq!(
            room_details.take_pending()[room_id.as_str()]
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [
                axon_core::RoomDetailSource::Metadata,
                axon_core::RoomDetailSource::SpaceGraph,
                axon_core::RoomDetailSource::Members
            ]
        );
        // Repeated repair is idempotent; it cannot recreate purged state.
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        assert!(room_details.take_pending().is_empty());
        // The SDK cache still holds the old redacted event. Even though its
        // content differs, it must not touch a newer Axon current-state event.
        let replacement = RoomStateUpsert {
            event_id: "$replacement:localhost",
            origin_ts: 20,
            content: Some(json!({"ban":80,"invite":40})),
            ..state
        };
        store.upsert_room_state(&replacement).await.unwrap();
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        let current = store
            .room_state(
                account.account_id,
                room_id.as_str(),
                "m.room.power_levels",
                "",
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.event_id, replacement.event_id);
        assert_eq!(current.content, replacement.content);
        assert_eq!(current.origin_ts, replacement.origin_ts);
        assert_eq!(current.redacted, None);
        assert_eq!(current.redaction_event_id, None);
        store
            .purge_room(account.account_id, room_id.as_str())
            .await
            .unwrap();
        reconcile_room(&ctx, &client, &room_id, true, &mut None).await;
        assert!(store
            .room_state(
                account.account_id,
                room_id.as_str(),
                "m.room.power_levels",
                ""
            )
            .await
            .unwrap()
            .is_none());
        store.delete_account_row(account.account_id).await.unwrap();
    }
}
