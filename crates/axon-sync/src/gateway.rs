//! The message gateway: turns high-level mutation requests into matrix-rust-sdk
//! send calls on the right account's [`Client`].
//!
//! [`SdkGateway`] owns *message semantics only* — building the ruma content for a
//! send / edit / redact / react and issuing it. It resolves the account's client
//! through the [`ClientManager`] (lazily connecting if needed) but knows nothing
//! about connection retry or caching; that is the manager's job. This is the
//! concrete capability `axon-server` adapts onto the API layer's `MessageSender`
//! port — `axon-api` never sees this type or any SDK type.

//!
//! Each method returns the resulting Matrix event id as a `String`. Errors are
//! [`GatewayError`], chosen so the composition-root adapter can map them onto
//! HTTP status without this crate knowing about HTTP.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axon_store::{RoomStateUpsert, Store};

use axon_core::{
    AccountDataFrame, AccountNotificationSettings, AccountNotificationSettingsChange,
    AttachmentBody, CreateRoomRequest, Formatted, LiveFrame, MatrixProfile, MediaAttachment,
    MediaSend, MediaSendKind, PowerLevelChanges, PublicRoomSummary, PublicRoomsPage,
    PublicRoomsQuery, Relation, ResolvedPowerLevels, ResolvedUserLevel, RoomDetailSource,
    RoomDetailsFrame, RoomNotificationSetting, RoomNotificationState, RoomPreset,
};
use matrix_sdk::attachment::{
    AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
};
use matrix_sdk::config::RequestConfig;
use matrix_sdk::room::futures::{SendMessageLikeEventResult, SendRawMessageLikeEvent};
use matrix_sdk::room::reply::{EnforceThread, Reply};
use matrix_sdk::room::Receipts;
use matrix_sdk::ruma::api::client::directory::get_public_rooms_filtered;
use matrix_sdk::ruma::api::client::membership::leave_room;
use matrix_sdk::ruma::api::client::profile::{AvatarUrl, DisplayName};
use matrix_sdk::ruma::api::client::room::{create_room, get_room_event, Visibility};
use matrix_sdk::ruma::api::error::{ErrorKind, RetryAfter};
use matrix_sdk::ruma::directory::Filter;
use matrix_sdk::ruma::events::reaction::ReactionEventContent;
use matrix_sdk::ruma::events::relation::{Annotation, Thread};
use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, AudioInfo, AudioMessageEventContent, EmoteMessageEventContent, FileInfo,
    FileMessageEventContent, FormattedBody, ImageMessageEventContent, MessageType,
    NoticeMessageEventContent, Relation as MessageRelation, ReplacementMetadata, ReplyWithinThread,
    RoomMessageEventContent, RoomMessageEventContentWithoutRelation, TextMessageEventContent,
    VideoInfo, VideoMessageEventContent,
};
use matrix_sdk::ruma::events::room::power_levels::{
    RoomPowerLevels, RoomPowerLevelsEventContent, UserPowerLevel,
};
use matrix_sdk::ruma::events::room::{ImageInfo, MediaSource, ThumbnailInfo};
use matrix_sdk::ruma::events::tag::{TagInfo, TagName, UserTagName};
use matrix_sdk::ruma::events::{
    AnySyncMessageLikeEvent, AnySyncStateEvent, AnySyncTimelineEvent, InitialStateEvent,
    StateEventType, SyncMessageLikeEvent,
};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{
    EventId, Int, OwnedEventId, OwnedRoomOrAliasId, OwnedServerName, OwnedTransactionId,
    OwnedUserId, RoomId, RoomOrAliasId, ServerName, UInt, UserId,
};
use matrix_sdk::{Client, Room, RoomState};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Duration;
use uuid::Uuid;

use axon_core::insecure_devices::SendTrustRefusal;
use matrix_sdk::encryption::OlmError;
use matrix_sdk_base::crypto::SessionRecipientCollectionError;

use crate::error::GatewayError;
use crate::homeserver_gate::{GateError, InteractiveCall, Outcome};
use crate::manager::{ClientManager, ClientRequest};
use crate::media_upload::{self, OriginalUploads};
use crate::upload_limits::UploadRefusals;

/// Map an SDK error from a send/fetch into a [`GatewayError`]. A homeserver
/// `M_FORBIDDEN` (e.g. redacting without the required power level) becomes
/// [`GatewayError::Forbidden`] so it surfaces as `403`; `M_BAD_STATE` (e.g.
/// unbanning a user who isn't banned, ADR 0068 M19b's `kick`/`ban`/`unban`) is
/// a caller mistake, not a homeserver fault, so it becomes
/// [`GatewayError::Invalid`] (`400`) rather than falling into the generic
/// upstream `502`. The SDK's own request timeout (30 s by default) becomes
/// [`GatewayError::Timeout`], a `504` like the adapter's outer deadline (ADR
/// 0121 decision 5): the homeserver never answered, so it may still complete
/// the call. Everything else is an upstream failure, and one the homeserver
/// gate counts as load is [`GatewayError::Overloaded`] (ADR 0122).
///
/// A refusal to collect the room key's recipients under insecure-device
/// exclusion becomes [`GatewayError::TrustRefused`] (ADR 0136 decision 7).
pub(crate) fn map_sdk_err(err: matrix_sdk::Error) -> GatewayError {
    if let Some(refusal) = trust_refusal(&err) {
        return GatewayError::TrustRefused(refusal);
    }
    // The homeserver gate's classification (ADR 0122), so the two cannot
    // disagree about what counts as a timeout or as load.
    let outcome = err.outcome();
    if outcome == Outcome::TimedOut {
        return GatewayError::Timeout(err.to_string());
    }
    match err.client_api_error_kind() {
        Some(ErrorKind::Forbidden) => GatewayError::Forbidden(err.to_string()),
        Some(ErrorKind::BadState) => GatewayError::Invalid(err.to_string()),
        _ if outcome == Outcome::Overloaded => GatewayError::Overloaded(err.to_string()),
        _ => GatewayError::Upstream(err.to_string()),
    }
}

/// The insecure-device refusal inside an SDK error, if it is one.
///
/// `CollectStrategy::IdentityBasedStrategy` refuses with
/// [`SessionRecipientCollectionError`] while sharing the room key, before the
/// event is sent; the SDK carries it as `OlmError` through `Room::send` and
/// `send_raw`. `VerifiedUserHasUnsignedDevice` is not mapped: only
/// `ErrorOnVerifiedUserProblem`, which Axon never sets, raises it.
pub(crate) fn trust_refusal(err: &matrix_sdk::Error) -> Option<SendTrustRefusal> {
    let matrix_sdk::Error::OlmError(olm) = err else {
        return None;
    };
    let OlmError::SessionRecipientCollectionError(collection) = olm.as_ref() else {
        return None;
    };
    match collection {
        SessionRecipientCollectionError::CrossSigningNotSetup => {
            Some(SendTrustRefusal::CrossSigningNotSetUp)
        }
        SessionRecipientCollectionError::SendingFromUnverifiedDevice => {
            Some(SendTrustRefusal::OwnDeviceNotCrossSigned)
        }
        SessionRecipientCollectionError::VerifiedUserChangedIdentity(users) => {
            let mut users: Vec<String> = users.iter().map(ToString::to_string).collect();
            users.sort_unstable();
            users.dedup();
            Some(SendTrustRefusal::VerifiedUserChangedIdentity(users))
        }
        SessionRecipientCollectionError::VerifiedUserHasUnsignedDevice(_) => None,
    }
}

/// [`map_sdk_err`] for an event send in `room`, which also logs a trust
/// refusal at info (ADR 0136 decision 13). Only encrypted event sends share a
/// room key, so only they can be refused this way. Reactions are not among
/// them: matrix-sdk 0.21 sends `m.reaction` in plaintext even in an encrypted
/// room, so the reaction path keeps plain [`map_sdk_err`].
fn map_send_err(account_id: Uuid, room: &Room) -> impl FnOnce(matrix_sdk::Error) -> GatewayError {
    let room_id = room.room_id().to_owned();
    move |err| log_trust_refusal(account_id, &room_id, map_sdk_err(err))
}

/// [`map_preview_send_error`] with [`map_send_err`]'s logging.
fn map_preview_send_err(
    account_id: Uuid,
    room: &Room,
) -> impl FnOnce(matrix_sdk::Error) -> GatewayError {
    let room_id = room.room_id().to_owned();
    move |err| log_trust_refusal(account_id, &room_id, map_preview_send_error(err))
}

fn send_rejected(error: GatewayError) -> GatewayError {
    GatewayError::SendRejected(Box::new(error))
}

/// Use one deadline for preparation and dispatch, classifying expiration by
/// the phase it interrupted. Disable transient retries so a final Matrix
/// refusal cannot hide an earlier transmission with an unknown outcome.
async fn send_receipted_event(
    room: &Room,
    account_id: Uuid,
    send: SendRawMessageLikeEvent<'_>,
    clock: &MediaClock,
) -> Result<SendMessageLikeEventResult, GatewayError> {
    let prepared = clock
        .run(async {
            send.with_request_config(RequestConfig::new().disable_retry())
                .prepare()
                .await
                .map_err(map_send_err(account_id, room))
        })
        .await
        .map_err(send_rejected)?;
    clock
        .run(async {
            prepared.await.map_err(|error| {
                use crate::media_attempt::{classify, Ended};
                match classify(&error, true, false) {
                    Ended::Failed(_) => {
                        if let Some(ErrorKind::LimitExceeded(limit)) = error.client_api_error_kind()
                        {
                            let delay = limit.retry_after.as_ref().and_then(|wait| match wait {
                                RetryAfter::Delay(delay) => Some(*delay),
                                RetryAfter::DateTime(at) => {
                                    at.duration_since(std::time::SystemTime::now()).ok()
                                }
                            });
                            return send_rejected(GatewayError::SendRateLimited(delay));
                        }
                        send_rejected(map_preview_send_err(account_id, room)(error))
                    }
                    Ended::Unknown => match map_send_err(account_id, room)(error) {
                        GatewayError::Forbidden(_) | GatewayError::Invalid(_) => {
                            GatewayError::Upstream("homeserver did not confirm the send".into())
                        }
                        other => other,
                    },
                }
            })
        })
        .await
}

fn log_trust_refusal(account_id: Uuid, room_id: &RoomId, err: GatewayError) -> GatewayError {
    if let GatewayError::TrustRefused(refusal) = &err {
        tracing::info!(
            %account_id,
            %room_id,
            code = refusal.code(),
            affected_user_ids = ?refusal.user_ids(),
            "send refused: insecure device exclusion",
        );
    }
    err
}

/// Only an explicit rejection of the preview-aware EVENT send proves its
/// size failure. Keep legacy routes and earlier media-upload errors unchanged.
fn map_preview_send_error(err: matrix_sdk::Error) -> GatewayError {
    if matches!(err.client_api_error_kind(), Some(ErrorKind::TooLarge)) {
        GatewayError::EventTooLarge
    } else {
        map_sdk_err(err)
    }
}

/// Whether this error is the homeserver positively denying that it knows the
/// room at all (ADR 0094).
///
/// The evidence is the `(status, errcode)` *pair*, not the errcode alone.
/// `M_UNKNOWN` is Matrix's catch-all — Synapse returns it for plenty of things
/// that are not "no such room" — so keying on the kind alone would delete a
/// user's pending invite on any unlucky upstream hiccup. A `404` carrying
/// `M_NOT_FOUND` or `M_UNKNOWN` in reply to a request that names one room is
/// the server saying it cannot resolve that room; both of Synapse's answers to
/// a purged room take this shape (`Not a known room` on leave,
/// `Can't join remote room because no servers that are in the room have been
/// provided.` on join).
///
/// `M_FORBIDDEN` is deliberately excluded at any status. ADR 0091's reasoning
/// still holds: with no local [`Room`] to corroborate against, a server ACL
/// and "not in that room" are indistinguishable, so `M_FORBIDDEN` stays
/// [`LeaveOutcome::Unconfirmed`] and keeps the row.
fn denies_knowing_room(err: &matrix_sdk::Error) -> bool {
    let Some(api_err) = err.as_client_api_error() else {
        return false;
    };
    is_room_gone_answer(api_err.status_code.as_u16(), err.client_api_error_kind())
}

/// The `(status, errcode)` predicate behind [`denies_knowing_room`], split out
/// so it can be tested without standing up an SDK error.
fn is_room_gone_answer(status: u16, kind: Option<&ErrorKind>) -> bool {
    status == 404 && matches!(kind, Some(ErrorKind::NotFound | ErrorKind::Unknown))
}

/// Homeserver answers that do not prove the membership is gone when we have
/// no local [`Room`], yet are not a retryable failure either. `M_FORBIDDEN` is
/// usually "not in that room", but it is also what a server ACL returns, and
/// the two cannot be told apart without a `Room` — so it is
/// [`LeaveOutcome::Unconfirmed`], not a hard error and not evidence.
///
/// `M_NOT_FOUND`/`M_UNKNOWN` used to land here too. They no longer do when
/// they arrive on a `404`: [`denies_knowing_room`] promotes that pair to
/// [`LeaveOutcome::Gone`], which is what lets a dead invite be cleared at all
/// (ADR 0094). Off a `404` they remain merely unconfirmed. A transport failure
/// (`None`) or any other kind stays a failure so the client can retry.
fn leave_fallback_is_unconfirmed(kind: Option<&ErrorKind>) -> bool {
    matches!(
        kind,
        Some(ErrorKind::Forbidden | ErrorKind::NotFound | ErrorKind::Unknown)
    )
}

/// Reject an operation on a room that isn't `Joined` (ADR 0068, M19d/M19e).
/// For a state *write*, the SDK's own `send_state_event`/`upload_avatar`
/// paths call `ensure_room_joined` internally and fail with a local
/// `Error::WrongRoomState` when they aren't — an SDK-local precondition
/// failure, not a homeserver response, so it carries no
/// `client_api_error_kind` and `map_sdk_err`'s catch-all would otherwise
/// surface it as a misleading `502` instead of a clean `400`. Shared by every
/// M19d state write (`set_name`, `set_topic`, `set_avatar`, `remove_avatar`)
/// and M19e's `set_power_levels` rather than duplicated per method; `set_tag`/
/// `remove_tag` don't call this because they write room account data via a
/// direct `client.send`, which the homeserver accepts regardless of local
/// join state. M19e's `power_levels` *read* also calls this — not because
/// the SDK needs it, but because without it `Room::power_levels()` would
/// happily return a left/banned/invited room's stale cached state, which is
/// exactly the kind of inconsistency-with-the-write-path this guard closes
/// everywhere else.
pub(crate) fn ensure_joined(room: &Room) -> Result<(), GatewayError> {
    if room.state() != RoomState::Joined {
        return Err(GatewayError::Invalid(format!(
            "cannot write room state in room state {:?}; the room must be joined",
            room.state()
        )));
    }
    Ok(())
}

/// Merge a [`PowerLevelChanges`] request into a resolved [`RoomPowerLevels`]
/// in place (ADR 0068, M19e): role thresholds first, then per-user levels.
/// Deliberately doesn't reuse matrix-sdk's own `RoomPowerLevelChanges` +
/// `apply()` — that type has no `users` field, so a caller wanting both a
/// role-threshold change and a promote/demote would need matrix-sdk's two
/// separate `apply_power_level_changes`/`update_power_levels` calls, each an
/// independent read-modify-send round trip. Two calls would fire two
/// `m.room.power_levels` state events for one client request and let
/// [`check_self_demotion_guardrail`] see a stale intermediate state between
/// them, so this merges both axes into one in-memory copy before a single
/// send in [`SdkGateway::set_power_levels`].
fn merge_power_level_changes(
    power_levels: &mut RoomPowerLevels,
    changes: &PowerLevelChanges,
) -> Result<(), GatewayError> {
    let to_level = |v: i64| -> Result<Int, GatewayError> {
        Int::try_from(v).map_err(|e| GatewayError::Invalid(format!("power level: {e}")))
    };
    if let Some(v) = changes.ban {
        power_levels.ban = to_level(v)?;
    }
    if let Some(v) = changes.invite {
        power_levels.invite = to_level(v)?;
    }
    if let Some(v) = changes.kick {
        power_levels.kick = to_level(v)?;
    }
    if let Some(v) = changes.redact {
        power_levels.redact = to_level(v)?;
    }
    if let Some(v) = changes.events_default {
        power_levels.events_default = to_level(v)?;
    }
    if let Some(v) = changes.state_default {
        power_levels.state_default = to_level(v)?;
    }
    if let Some(v) = changes.users_default {
        power_levels.users_default = to_level(v)?;
    }
    for (user_id, level) in &changes.users {
        let user_id = parse_user_id(user_id)?;
        // From room version 12 a creator holds an infinite level and must not
        // appear in `users` (ADR 0137, issue 324). Refuse here, naming the
        // user, rather than leave it to the event-content conversion: that
        // error names no one, and a level equal to `users_default` would be
        // merged away below and return success without changing anything.
        if power_levels
            .rules
            .privileged_creators
            .as_ref()
            .is_some_and(|creators| creators.contains(&user_id))
        {
            return Err(GatewayError::Invalid(format!(
                "{user_id} is a creator of this room and holds an infinite power level \
                 (room version 12 and later); a creator's level cannot be set"
            )));
        }
        let level = to_level(*level)?;
        // Mirrors matrix-sdk's own `Room::update_power_levels`: a level equal
        // to the room's default carries no information as an explicit
        // override, so drop the entry instead of writing a needless one into
        // the persisted event content.
        if level == power_levels.users_default {
            power_levels.users.remove(&user_id);
        } else {
            power_levels.users.insert(user_id, level);
        }
    }
    Ok(())
}

/// Resolve a room's [`RoomPowerLevels`] into the wire-neutral read shape
/// (ADR 0068 M19e; ADR 0137 decision 4). `privileged_creators` comes from the
/// room version's rules and is sorted so the response is stable; `own_level`
/// uses ruma's `for_user`, which applies the same rules, so a room-version-12
/// creator reads as infinite even though they never appear in `users`
/// (issue 324).
fn resolve_power_levels(
    power_levels: RoomPowerLevels,
    own_user_id: &UserId,
    account_id: Uuid,
    room_id: &str,
) -> ResolvedPowerLevels {
    let own_level = match power_levels.for_user(own_user_id) {
        UserPowerLevel::Infinite => ResolvedUserLevel::Infinite,
        UserPowerLevel::Int(level) => ResolvedUserLevel::Int(level.into()),
        // `UserPowerLevel` is non-exhaustive. A future variant is not a level
        // Axon can state honestly, so it reads as the room default rather
        // than inventing a privilege. Clients are told to trust `own_level`,
        // so an under-report here would bring back issue 324's symptom
        // without a trace; the warning makes it visible.
        unknown => {
            tracing::warn!(
                %account_id,
                %room_id,
                level = ?unknown,
                "power_levels: unknown resolved level kind; reporting users_default as own_level"
            );
            ResolvedUserLevel::Int(power_levels.users_default.into())
        }
    };
    let mut privileged_creators: Vec<String> = power_levels
        .rules
        .privileged_creators
        .iter()
        .flatten()
        .map(ToString::to_string)
        .collect();
    privileged_creators.sort_unstable();
    ResolvedPowerLevels {
        ban: power_levels.ban.into(),
        invite: power_levels.invite.into(),
        kick: power_levels.kick.into(),
        redact: power_levels.redact.into(),
        events_default: power_levels.events_default.into(),
        state_default: power_levels.state_default.into(),
        users_default: power_levels.users_default.into(),
        users: power_levels
            .users
            .into_iter()
            .map(|(user_id, level)| (user_id.to_string(), level.into()))
            .collect(),
        privileged_creators,
        own_level,
    }
}

/// Reject a power-level write that would *itself* drop the caller's own
/// resolved level below what's needed to send another `m.room.power_levels`
/// event, unless `acknowledge` is set (ADR 0068, M19e). This is the one
/// guardrail in the whole M19 batch that `map_sdk_err`'s `M_FORBIDDEN` →
/// `403` mapping can't provide: the homeserver accepts a self-demoting
/// power-level write at the protocol level, so it succeeds and permanently
/// strands the caller with no way to self-correct — there is no error for
/// Axon to translate, only a state to refuse to reach.
///
/// Takes both `before` (the room's power levels prior to this request) and
/// `merged` (the same, with this request's changes applied) rather than just
/// `merged`: comparing only the resulting level would also reject a request
/// from a caller who *already* couldn't self-correct before this write ever
/// happened (e.g. a no-op body, or a change that doesn't touch their own
/// level at all) — a real case the gateway's own test suite caught. That
/// caller isn't stranded *by this request*, so `acknowledge_self_demotion`
/// wouldn't actually rescue them (the homeserver will reject the send with
/// its own `M_FORBIDDEN` regardless, since it enforces the identical
/// sender-level-vs-required check against the room's real state), and
/// telling them to set it would be misleading. Only a transition from
/// "could self-correct" to "can't" is this guardrail's concern; an
/// already-insufficient caller is left to the ordinary `map_sdk_err`
/// `Forbidden` → `403` path.
fn check_self_demotion_guardrail(
    before: &RoomPowerLevels,
    merged: &RoomPowerLevels,
    own_user_id: &UserId,
    acknowledge: bool,
) -> Result<(), GatewayError> {
    if acknowledge {
        return Ok(());
    }

    let required_before = before.for_state(StateEventType::RoomPowerLevels);
    let own_level_before = before.for_user(own_user_id);
    if own_level_before < required_before {
        return Ok(());
    }

    let required_after = merged.for_state(StateEventType::RoomPowerLevels);
    let own_level_after = merged.for_user(own_user_id);
    if own_level_after < required_after {
        return Err(GatewayError::Invalid(format!(
            "this change would drop your own power level ({own_level_after:?}) below \
             {required_after} (the level required to send m.room.power_levels), leaving no \
             way to self-correct; set acknowledge_self_demotion to proceed anyway"
        )));
    }
    Ok(())
}

/// The newest event matrix-sdk has loaded for `room`, which is the last one its
/// unread counts cover. In memory only: that is what the counts are computed
/// over. `None` when nothing is loaded.
///
/// A cache that cannot be read is an error, not `None`: the counts may cover
/// events nobody here can name, and a receipt on an older one would report the
/// room read while its badge stays.
async fn newest_cached_event(room: &Room) -> Result<Option<OwnedEventId>, GatewayError> {
    let room_id = room.room_id();
    let client = room.client();
    // `None` only when the client was built without the event cache, which
    // Axon's builders never do.
    let Some(event_cache) = client.event_cache() else {
        return Ok(None);
    };
    let newest = async {
        let (cache, _drop_handles) = event_cache.room(room_id).await?;
        cache
            .rfind_map_event_in_memory_by(|event| event.event_id().map(ToOwned::to_owned))
            .await
    };
    newest
        .await
        .map_err(|err| GatewayError::Internal(format!("reading the room event cache: {err}")))
}

/// Parse a Matrix event id targeted by a mutation, mapping a malformed one to
/// [`GatewayError::Invalid`] (a clean `400`) instead of letting it reach the
/// homeserver. Shared by every method that addresses an existing event: edit,
/// redact, react, and the read-receipt send.
fn parse_event_id(event_id: &str) -> Result<OwnedEventId, GatewayError> {
    EventId::parse(event_id).map_err(|e| GatewayError::Invalid(format!("event id: {e}")))
}

/// Parse a Matrix user id targeted by a membership mutation (invite/kick/
/// ban/unban), mapping a malformed one to [`GatewayError::Invalid`] instead of
/// letting it reach the homeserver.
fn parse_user_id(user_id: &str) -> Result<OwnedUserId, GatewayError> {
    UserId::parse(user_id).map_err(|e| GatewayError::Invalid(format!("user id: {e}")))
}

/// Parse a room id or alias targeted by a room-entry mutation (join/knock;
/// ADR 0068, M19c), mapping a malformed one to [`GatewayError::Invalid`]
/// instead of letting it reach the homeserver. `RoomOrAliasId` accepts both a
/// bare room id (`!...`) and an alias (`#...`), so callers don't need to
/// distinguish the two up front.
fn parse_room_id_or_alias(id: &str) -> Result<OwnedRoomOrAliasId, GatewayError> {
    RoomOrAliasId::parse(id).map_err(|e| GatewayError::Invalid(format!("room id or alias: {e}")))
}

/// Shared `ServerName::parse` call behind [`parse_server_name`] and
/// [`parse_server_names`] — the two differ only in how they format the
/// resulting `GatewayError` (one server name vs. naming which entry in a
/// list failed), so both build on this one parse instead of each calling
/// `ServerName::parse` independently.
fn try_parse_server_name(name: &str) -> Result<OwnedServerName, matrix_sdk::ruma::IdParseError> {
    ServerName::parse(name)
}

/// Parse a single target server name for a directory search (ADR 0068,
/// M19f's `public_rooms_filtered`'s `server` field), mapping a malformed one
/// to [`GatewayError::Invalid`] instead of letting it reach the homeserver.
fn parse_server_name(name: &str) -> Result<OwnedServerName, GatewayError> {
    try_parse_server_name(name).map_err(|e| GatewayError::Invalid(format!("server: {e}")))
}

/// Parse the `server_names` hints a join/knock caller supplies for federation
/// resolution (ruma's `via`) of an alias/id this account's client has no
/// direct path to.
fn parse_server_names(names: &[String]) -> Result<Vec<OwnedServerName>, GatewayError> {
    names
        .iter()
        .map(|name| {
            try_parse_server_name(name)
                .map_err(|e| GatewayError::Invalid(format!("server name {name:?}: {e}")))
        })
        .collect()
}

/// Upper bound on a room tag's wire-form byte length (ADR 0068, M19d review).
/// Not itself a hard limit the Matrix spec text calls out for `m.tag`, but a
/// deterministic Axon-side cap so a pathologically long custom tag name fails
/// as a clean `400` here rather than round-tripping to the homeserver and
/// coming back as a homeserver-dependent rejection — the same reasoning
/// behind this crate's other upload-metadata caps
/// (`MAX_FILENAME_CHARS`/`MAX_CONTENT_TYPE_CHARS` in
/// `axon-api::routes::uploads`), whose 255-byte value this mirrors.
const MAX_TAG_NAME_BYTES: usize = 255;

/// Parse a room tag's wire form (ADR 0068, M19d) into a [`TagName`],
/// accepting only the three well-known names (`m.favourite`, `m.lowpriority`,
/// `m.server_notice`) and `u.`-prefixed custom tags, rejecting anything else
/// as [`GatewayError::Invalid`]. This validation can't be left to `TagName`
/// itself: its `From<T: AsRef<str>>` conversion is infallible — any
/// unrecognized string silently becomes `TagName::_Custom` — so an unvalidated
/// tag would round-trip to the homeserver as a made-up, non-namespaced tag
/// instead of failing clean at the API boundary.
///
/// The custom-tag branch delegates its `u.`-prefix check to `UserTagName`'s
/// own `FromStr` rather than re-deriving it, so a future change to what ruma
/// considers a valid custom tag is picked up here automatically. `UserTagName`
/// alone accepts a bare `u.` (any string starting with `u.` parses, including
/// itself), which is why this narrows further with its own `len()` check: a
/// nameless custom tag has nothing to sort/display by, so it's still rejected
/// — deliberately stricter than ruma, not a plain passthrough of it.
fn parse_tag_name(tag: &str) -> Result<TagName, GatewayError> {
    let invalid = || {
        GatewayError::Invalid(format!(
            "tag: must be m.favourite, m.lowpriority, m.server_notice, or u.<name>, got {tag:?}"
        ))
    };
    if tag.len() > MAX_TAG_NAME_BYTES {
        return Err(GatewayError::Invalid(format!(
            "tag: must be at most {MAX_TAG_NAME_BYTES} bytes, got {}",
            tag.len()
        )));
    }
    match tag {
        "m.favourite" | "m.lowpriority" | "m.server_notice" => Ok(TagName::from(tag)),
        _ => tag
            .parse::<UserTagName>()
            .ok()
            .filter(|_| tag.len() > "u.".len())
            .map(TagName::User)
            .ok_or_else(invalid),
    }
}

/// Validate a room tag's `order` (ADR 0068, M19d review) against the Matrix
/// spec's documented range for `m.tag`'s `order` field: a number in `[0, 1]`.
/// Ruma's own `TagInfo` carries `order` as a bare `Option<f64>` with no range
/// check, so an out-of-range value would otherwise round-trip to the
/// homeserver instead of failing clean at the API boundary. `NaN` and
/// infinities fail every comparison against the range and so are rejected by
/// the same guard without a separate check.
fn validate_tag_order(order: Option<f64>) -> Result<Option<f64>, GatewayError> {
    match order {
        Some(value) if !(0.0..=1.0).contains(&value) => Err(GatewayError::Invalid(format!(
            "tag order must be between 0 and 1, got {value}"
        ))),
        _ => Ok(order),
    }
}

/// Local `m.tag` mutation to persist after the homeserver write succeeds
/// (ADR 0103). `Room::set_tag` / `remove_tag` only talk to the homeserver —
/// they do not update the SDK's local account-data store — so the next
/// `GET /v1/rooms` would otherwise wait for the sync echo.
enum TagWrite<'a> {
    Set { tag: &'a str, order: Option<f64> },
    Remove { tag: &'a str },
}

/// Upsert the room's `m.tag` row and fan out `account_data.changed`. A store
/// failure is logged, never fatal to the homeserver write: the sync echo will
/// reconcile, and failing the HTTP call after the tag is already set upstream
/// would make a retry look like a duplicate.
async fn persist_local_m_tag(
    store: &Store,
    live_tx: &broadcast::Sender<LiveFrame>,
    account_id: Uuid,
    room_id: &str,
    write: TagWrite<'_>,
) {
    let result = match write {
        TagWrite::Set { tag, order } => store
            .apply_room_tag(account_id, room_id, tag, order)
            .await
            .map(Some),
        TagWrite::Remove { tag } => store.remove_room_tag(account_id, room_id, tag).await,
    };
    match result {
        Ok(Some(content)) => {
            let _ = live_tx.send(LiveFrame::AccountDataChanged(AccountDataFrame {
                account_id,
                room_id: Some(room_id.to_owned()),
                event_type: "m.tag".to_owned(),
                content,
            }));
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                room_id,
                error = %err,
                "failed to upsert local m.tag after homeserver write"
            );
        }
    }
}

/// Store global account data of `event_type` as the homeserver now has it, and
/// fan out `account_data.changed`. Logged rather than returned on failure, for
/// [`persist_local_m_tag`]'s reason: the homeserver write stands, and the sync
/// echo reconciles.
async fn persist_local_account_data(
    store: &Store,
    live_tx: &broadcast::Sender<LiveFrame>,
    account_id: Uuid,
    event_type: &str,
    content: serde_json::Value,
) {
    let upsert = axon_store::AccountDataUpsert {
        account_id,
        room_id: None,
        event_type,
        content: content.clone(),
    };
    if let Err(err) = store.upsert_account_data(&upsert).await {
        tracing::warn!(
            account_id = %account_id,
            event_type,
            error = %err,
            "failed to upsert local account data after homeserver write"
        );
        return;
    }
    let _ = live_tx.send(LiveFrame::AccountDataChanged(AccountDataFrame {
        account_id,
        room_id: None,
        event_type: event_type.to_owned(),
        content,
    }));
}

fn map_preset(preset: RoomPreset) -> create_room::v3::RoomPreset {
    match preset {
        RoomPreset::Private => create_room::v3::RoomPreset::PrivateChat,
        RoomPreset::Public => create_room::v3::RoomPreset::PublicChat,
        RoomPreset::TrustedPrivate => create_room::v3::RoomPreset::TrustedPrivateChat,
    }
}

/// Build the ruma create-room request from Axon's own request shape
/// (ADR 0068, M19c). `encrypted` becomes an `m.room.encryption` entry in
/// `initial_state` rather than a post-hoc `Room::enable_encryption()` call,
/// so an encrypted room is encrypted from its very first (`m.room.create`)
/// transaction — there is no window where the room exists but isn't yet
/// encrypted. Pure function: unit-testable without a live `Client`/`Room`.
fn build_create_room_request(
    request: CreateRoomRequest,
) -> Result<create_room::v3::Request, GatewayError> {
    let invite = request
        .invite
        .iter()
        .map(|user_id| parse_user_id(user_id))
        .collect::<Result<Vec<_>, _>>()?;
    let initial_state = if request.encrypted {
        vec![InitialStateEvent::with_empty_state_key(
            RoomEncryptionEventContent::with_recommended_defaults(),
        )
        .to_raw_any()]
    } else {
        Vec::new()
    };
    let mut built = create_room::v3::Request::new();
    built.name = request.name;
    built.topic = request.topic;
    built.invite = invite;
    built.is_direct = request.is_direct;
    built.visibility = if request.public {
        Visibility::Public
    } else {
        Visibility::Private
    };
    built.preset = request.preset.map(map_preset);
    built.initial_state = initial_state;
    Ok(built)
}

/// The mimetype a media event declares for `kind` (ADR 0142 section 1).
///
/// `image`, `video` and `audio` keep the declared type, which must have the
/// kind's major type: `image/*`, `video/*` or `audio/*`. Anything else is
/// [`GatewayError::Invalid`], a `400`. An `image` with no type is sent as
/// `image/png`, as it always has been; a `video` or `audio` with no type is
/// rejected, because no one type stands for every video or audio file.
///
/// `file` accepts any type, but rewrites `image/*`, `video/*` and `audio/*` to
/// `application/octet-stream`. matrix-sdk's `send_attachment` picks
/// `m.image`, `m.video` or `m.audio` from the major type, so without the
/// rewrite a `file` upload would not send as `m.file`. A client that stages a
/// video as `file`, as every client did before the `video` kind, sends exactly
/// what it sent before.
pub(crate) fn effective_mime(
    kind: MediaSendKind,
    content_type: Option<&str>,
) -> Result<mime::Mime, GatewayError> {
    let parsed = content_type
        .map(|value| {
            value
                .parse::<mime::Mime>()
                .map_err(|e| GatewayError::Invalid(format!("content_type: {e}")))
        })
        .transpose()?;
    let (required, article) = match kind {
        MediaSendKind::Image => (mime::IMAGE, "an"),
        MediaSendKind::Video => (mime::VIDEO, "a"),
        MediaSendKind::Audio => (mime::AUDIO, "an"),
        MediaSendKind::File => {
            let parsed = parsed.unwrap_or(mime::APPLICATION_OCTET_STREAM);
            return Ok(
                if matches!(parsed.type_(), mime::IMAGE | mime::AUDIO | mime::VIDEO) {
                    mime::APPLICATION_OCTET_STREAM
                } else {
                    parsed
                },
            );
        }
    };
    match parsed {
        Some(parsed) if parsed.type_() == required => Ok(parsed),
        None if kind == MediaSendKind::Image => Ok(mime::IMAGE_PNG),
        _ => Err(GatewayError::Invalid(format!(
            "{required} uploads must have {article} {required}/* content type"
        ))),
    }
}

/// The event's `info` for `attachment`: its size, and the dimensions and
/// duration its kind can carry (ADR 0142 section 4). The API has already
/// refused a field the kind cannot carry; one that slips through is dropped
/// here rather than sent.
pub(crate) fn attachment_info(
    attachment: &MediaAttachment,
) -> Result<AttachmentInfo, GatewayError> {
    let size = UInt::new(attachment.size_bytes).ok_or_else(|| {
        GatewayError::Invalid("upload is too large for Matrix metadata".to_owned())
    })?;
    let matrix_int = |value: Option<u64>| {
        value
            .map(|value| {
                UInt::new(value).ok_or_else(|| {
                    GatewayError::Invalid("media info is too large for Matrix metadata".into())
                })
            })
            .transpose()
    };
    let width = matrix_int(attachment.width)?;
    let height = matrix_int(attachment.height)?;
    let duration = attachment.duration_ms.map(std::time::Duration::from_millis);
    Ok(match attachment.kind {
        MediaSendKind::Image => AttachmentInfo::Image(BaseImageInfo {
            size: Some(size),
            width,
            height,
            ..BaseImageInfo::default()
        }),
        MediaSendKind::Video => AttachmentInfo::Video(BaseVideoInfo {
            size: Some(size),
            width,
            height,
            duration,
            ..BaseVideoInfo::default()
        }),
        MediaSendKind::Audio => AttachmentInfo::Audio(BaseAudioInfo {
            size: Some(size),
            duration,
            ..BaseAudioInfo::default()
        }),
        MediaSendKind::File => AttachmentInfo::File(BaseFileInfo { size: Some(size) }),
    })
}

/// Build the SDK [`Reply`] for a media send that carries a `reply_to` — a
/// plain reply, or an explicit reply scoped to a thread. Returns `None` for an
/// unrelated send. The `thread_root`-only "thread member, not a reply" shape
/// is *not* handled here: [`thread_member_root`] intercepts it before this
/// function is ever called, because the SDK's `Reply`/`make_for_thread` has
/// no way to express it without a fallback `m.in_reply_to` (see
/// [`SdkGateway::send_media`]).
pub(crate) fn attachment_reply(relation: Relation<'_>) -> Result<Option<Reply>, GatewayError> {
    let Some(reply_to) = relation
        .reply_to
        .map(|id| EventId::parse(id).map_err(|e| GatewayError::Invalid(format!("reply_to: {e}"))))
        .transpose()?
    else {
        return Ok(None);
    };

    let (enforce_thread, add_mentions) = if let Some(root) = relation.thread_root {
        EventId::parse(root).map_err(|e| GatewayError::Invalid(format!("thread_root: {e}")))?;
        (
            EnforceThread::Threaded(ReplyWithinThread::Yes),
            AddMentions::Yes,
        )
    } else {
        (EnforceThread::Unthreaded, AddMentions::Yes)
    };
    Ok(Some(Reply {
        event_id: reply_to,
        enforce_thread,
        add_mentions,
    }))
}

/// Whether `relation` is the "thread member, not a reply" shape (`thread_root`
/// set, `reply_to` absent) — the one shape [`attachment_reply`] can't build.
/// Returns the parsed thread root when so; `None` for every other shape (no
/// relation, a plain reply, or an explicit in-thread reply), which the caller
/// should route through the normal SDK attachment/reply path instead.
pub(crate) fn thread_member_root(
    relation: Relation<'_>,
) -> Result<Option<OwnedEventId>, GatewayError> {
    match (relation.thread_root, relation.reply_to) {
        (Some(root), None) => {
            Ok(Some(EventId::parse(root).map_err(|e| {
                GatewayError::Invalid(format!("thread_root: {e}"))
            })?))
        }
        _ => Ok(None),
    }
}

/// Upload `bytes` for a media send: an encrypted upload (`EncryptedFile`) when
/// `encrypted`, a plain one otherwise. The caller decides `encrypted` once per
/// send, so an attachment and its thumbnail always agree, as they did inside
/// `Room::send_attachment` (matrix-sdk 0.21 `prepare_and_send_attachment`).
/// A refusal as too large is reported to `refusals` here, before a caller
/// that tolerates the failure (a thumbnail) can discard it.
async fn upload_media_source_with_encryption(
    room: &Room,
    content_type: &mime::Mime,
    bytes: Vec<u8>,
    encrypted: bool,
    refusals: &UploadRefusals,
) -> Result<MediaSource, GatewayError> {
    if encrypted {
        let mut cursor = std::io::Cursor::new(bytes);
        let file = room
            .client()
            .upload_encrypted_file(&mut cursor)
            .await
            .map_err(|err| map_upload_err(err, refusals))?;
        Ok(MediaSource::Encrypted(Box::new(file)))
    } else {
        let resp = room
            .client()
            .media()
            .upload(content_type, bytes, None)
            .await
            .map_err(|err| map_upload_err(err, refusals))?;
        Ok(MediaSource::Plain(resp.content_uri))
    }
}

/// An avatar's bytes. Avatars are claimed whole, under their own ceiling
/// (ADR 0143 section 6), so a staged file here is a wiring mistake.
fn avatar_bytes(attachment: MediaAttachment) -> Result<Vec<u8>, GatewayError> {
    attachment
        .body
        .into_bytes()
        .ok_or_else(|| GatewayError::Invalid("an avatar must be claimed whole".to_owned()))
}

/// [`map_sdk_err`] for a media upload (only the upload: an event's own `413`
/// is [`GatewayError::EventTooLarge`]), except that one refused as too large
/// is [`GatewayError::UploadTooLarge`] and is reported to `refusals` (ADR 0143
/// section 6):
/// - a `413` from the homeserver or a proxy in front of it, whatever its
///   body, asks for a fresh look at the homeserver's limit;
/// - the SDK's own refusal names the `m.upload.size` it cached on the
///   client's first upload and keeps for the client's life, which caps the
///   advertised limit instead, since no lookup changes it.
fn map_upload_err(err: matrix_sdk::Error, refusals: &UploadRefusals) -> GatewayError {
    use matrix_sdk::media::MediaError;
    use matrix_sdk::ruma::exports::http::StatusCode;
    if let matrix_sdk::Error::Media(MediaError::MediaTooLargeToUpload { max, .. }) = &err {
        refusals.client_refused(u64::from(*max));
        return GatewayError::UploadTooLarge(err.to_string());
    }
    if err
        .as_client_api_error()
        .is_some_and(|api| api.status_code == StatusCode::PAYLOAD_TOO_LARGE)
    {
        refusals.homeserver_refused();
        return GatewayError::UploadTooLarge(err.to_string());
    }
    map_sdk_err(err)
}

/// Cached NotEncrypted is insufficient for a media or preview upload: a
/// newly created encrypted room can have that value until sync catches up. Fetch directly
/// before permitting plaintext, and persist positive evidence under the SDK
/// store lock so the eventual event send uses the same encryption decision.
pub(crate) async fn fresh_room_encryption(
    room: &Room,
    account_id: Uuid,
) -> Result<bool, GatewayError> {
    use matrix_sdk::ruma::api::client::state::get_state_event_for_key;
    use matrix_sdk::ruma::events::room::encryption::PossiblyRedactedRoomEncryptionEventContent;

    if room.encryption_settings().is_some() {
        return Ok(true);
    }
    let request = get_state_event_for_key::v3::Request::new(
        room.room_id().to_owned(),
        StateEventType::RoomEncryption,
        String::new(),
    );
    let response = match room.client().send(request).await {
        Ok(response) => Some(
            response
                .into_content()
                .deserialize_as_unchecked::<PossiblyRedactedRoomEncryptionEventContent>()
                .map_err(|_| GatewayError::Upstream("invalid room encryption state".into()))?,
        ),
        Err(err) if err.client_api_error_kind() == Some(&ErrorKind::NotFound) => None,
        Err(err) => return Err(map_sdk_err(err.into())),
    };
    let base_room: &matrix_sdk_base::Room = room;
    let mut encrypted = false;
    base_room
        .update_and_save_room_info(|mut info| {
            info.set_encryption_event(response);
            info.mark_encryption_state_synced();
            encrypted = info.encryption_state().is_encrypted();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await
        .map_err(|_| GatewayError::Upstream("could not persist room encryption state".into()))?;
    tracing::debug!(%account_id, room_id = %room.room_id(), encrypted, "confirmed room encryption state");
    Ok(encrypted)
}

/// Build the `m.image`, `m.file`, `m.video` or `m.audio` [`MessageType`] for
/// an already-uploaded `source`, mirroring matrix-sdk's private
/// `make_media_type!` for the kinds [`MediaSendKind`] supports. The event type
/// follows `kind`; `content_type` is the one [`effective_mime`] chose for it,
/// so its major type agrees with the one the SDK would pick from.
///
/// A caption becomes the event body (with the original filename kept in
/// `filename`, and its HTML, if any, in `formatted_body`); otherwise the
/// filename is the body and `filename` is left unset, matching
/// `Room::send_attachment`'s convention (MSC2530).
///
/// An uploaded `thumbnail` becomes `thumbnail_source` and `thumbnail_info`
/// on an `m.image`, `m.video` or `m.file`, as the SDK's macro sets them.
/// `m.audio` has no thumbnail in the Matrix spec, so it is dropped there.
pub(crate) fn media_message_type(
    kind: MediaSendKind,
    filename: String,
    content_type: &mime::Mime,
    source: MediaSource,
    info: AttachmentInfo,
    caption: Option<TextMessageEventContent>,
    thumbnail: Option<(MediaSource, Box<ThumbnailInfo>)>,
) -> MessageType {
    let (body, formatted, filename) = match caption {
        Some(TextMessageEventContent {
            body, formatted, ..
        }) => (body, formatted, Some(filename)),
        None => (filename, None, None),
    };
    let mimetype = Some(content_type.as_ref().to_owned());
    let (thumbnail_source, thumbnail_info) = thumbnail.unzip();

    match kind {
        MediaSendKind::Image => {
            let mut info: ImageInfo = info.into();
            info.mimetype = mimetype;
            info.thumbnail_source = thumbnail_source;
            info.thumbnail_info = thumbnail_info;
            let mut content = ImageMessageEventContent::new(body, source);
            content.formatted = formatted;
            content.filename = filename;
            content.info = Some(Box::new(info));
            MessageType::Image(content)
        }
        MediaSendKind::File => {
            let mut info: FileInfo = info.into();
            info.mimetype = mimetype;
            info.thumbnail_source = thumbnail_source;
            info.thumbnail_info = thumbnail_info;
            let mut content = FileMessageEventContent::new(body, source);
            content.formatted = formatted;
            content.filename = filename;
            content.info = Some(Box::new(info));
            MessageType::File(content)
        }
        MediaSendKind::Video => {
            let mut info: VideoInfo = info.into();
            info.mimetype = mimetype;
            info.thumbnail_source = thumbnail_source;
            info.thumbnail_info = thumbnail_info;
            let mut content = VideoMessageEventContent::new(body, source);
            content.formatted = formatted;
            content.filename = filename;
            content.info = Some(Box::new(info));
            MessageType::Video(content)
        }
        MediaSendKind::Audio => {
            let mut info: AudioInfo = info.into();
            info.mimetype = mimetype;
            let mut content = AudioMessageEventContent::new(body, source);
            content.formatted = formatted;
            content.filename = filename;
            content.info = Some(Box::new(info));
            MessageType::Audio(content)
        }
    }
}

fn preview_validation_error(error: axon_core::link_preview::PreviewError) -> GatewayError {
    match error {
        axon_core::link_preview::PreviewError::Invalid => {
            GatewayError::Invalid("invalid link preview metadata".into())
        }
        _ => GatewayError::EventTooLarge,
    }
}

fn preview_image_info(
    metadata: &axon_core::link_preview::PreviewMetadata,
    image: &axon_core::link_preview::PreviewImage,
) -> Value {
    let mut value = axon_core::link_preview::entry(metadata);
    value["matrix:image:size"] = json!(image.bytes.len());
    value["og:image:type"] = json!(image.mimetype);
    value["og:image:width"] = json!(image.width);
    value["og:image:height"] = json!(image.height);
    value
}

/// One preview's MSC4095 entry, uploading its image, if it has one, into
/// `room` (encrypted when `encrypted`).
pub(crate) async fn preview_entry(
    room: &Room,
    preview: axon_core::link_preview::LinkPreview,
    encrypted: bool,
    refusals: &UploadRefusals,
) -> Result<Value, GatewayError> {
    use axon_core::link_preview::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};
    let Some(image) = preview.image else {
        return Ok(axon_core::link_preview::entry(&preview.metadata));
    };
    if image.bytes.len() as u64 > MAX_IMAGE_BYTES
        || image.width == 0
        || image.height == 0
        || u64::from(image.width) * u64::from(image.height) > MAX_IMAGE_PIXELS
    {
        return Err(GatewayError::Invalid("invalid preview image limits".into()));
    }
    let mimetype = image
        .mimetype
        .parse()
        .map_err(|_| GatewayError::Invalid("invalid preview image MIME".into()))?;
    let entry = preview_image_info(&preview.metadata, &image);
    let source =
        upload_media_source_with_encryption(room, &mimetype, image.bytes, encrypted, refusals)
            .await?;
    set_preview_source(entry, source)
}

fn set_preview_source(mut value: Value, source: MediaSource) -> Result<Value, GatewayError> {
    validate_preview_media_source(&source)?;
    match source {
        MediaSource::Plain(url) => value["og:image"] = json!(url),
        MediaSource::Encrypted(file) => value["matrix:image:encrypted"] = json!(file),
    }
    Ok(value)
}

pub(crate) fn validate_preview_media_source(source: &MediaSource) -> Result<(), GatewayError> {
    use axon_core::link_preview::MAX_MXC_LENGTH;
    let url = match source {
        MediaSource::Plain(url) => url.as_str(),
        MediaSource::Encrypted(file) => file.url.as_str(),
    };
    if url.len() > MAX_MXC_LENGTH
        || axon_core::media::parse_mxc(url).is_none()
        || serde_json::to_vec(source).map_or(true, |v| {
            v.len() > axon_core::link_preview::MAX_MEDIA_SOURCE_BYTES
        })
    {
        return Err(GatewayError::Invalid(
            "invalid preview media URI from homeserver; event was not dispatched".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn media_content_with_relation(
    room: &Room,
    mut content: RoomMessageEventContent,
    relation: Relation<'_>,
) -> Result<RoomMessageEventContent, GatewayError> {
    if let Some(reply) = attachment_reply(relation)? {
        return Box::pin(room.make_reply_event(content.into(), reply))
            .await
            .map_err(|_| GatewayError::Upstream("could not prepare media reply".into()));
    }
    if let Some(root) = thread_member_root(relation)? {
        content.relates_to = Some(MessageRelation::Thread(Thread::without_fallback(root)));
    }
    Ok(content)
}

/// [`SdkGateway::send_with_previews`] once the room is resolved. Everything a
/// request can get wrong, the attachment's kind and type included, is checked
/// before the first upload.
///
/// With an attachment, each step has its own bound, as in
/// [`send_media_in_room`]: the preview images and the original under the
/// upload bound, the thumbnail under its own, then the event under the event
/// bound. A text send has no attachment, so its whole send, preview images
/// included, is one upload budget, as before (see [`MediaSendBounds`]).
async fn send_with_previews_in_room(
    room: &Room,
    account_id: Uuid,
    message: axon_core::link_preview::PreviewSend<'_>,
    attachment: Option<MediaSend>,
    txn_id: Option<&str>,
    mut clock: MediaClock,
) -> Result<SendMessageLikeEventResult, GatewayError> {
    use axon_core::link_preview;
    link_preview::preflight(
        message.body,
        message.formatted,
        message.relation,
        &message
            .previews
            .iter()
            .map(|p| (p.metadata.clone(), p.image.is_some()))
            .collect::<Vec<_>>(),
        attachment.is_some(),
    )
    .map_err(preview_validation_error)?;
    // Validate everything before any upload: the relation, and the
    // attachment too. A kind that does not match its type must fail before a
    // preview image is uploaded, or each retry would upload another orphaned
    // copy of it.
    message_relates_to(message.relation)?;
    let attachment = attachment
        .map(|send| {
            let attachment = &send.attachment;
            if attachment.filename.len() > 1024
                || attachment
                    .content_type
                    .as_ref()
                    .is_some_and(|s| s.len() > 256)
            {
                return Err(GatewayError::Invalid(
                    "media filename/type exceeds preview-aware send limits".into(),
                ));
            }
            let mime = effective_mime(attachment.kind, attachment.content_type.as_deref())?;
            attachment_info(attachment)?;
            Ok((send, mime))
        })
        .transpose()?;
    ensure_joined(room)?;
    // A cached false state can also expose the message itself. Keep one
    // fresh lookup even for metadata-only sends, including explicit opt-out.
    let encrypted = clock
        .run(fresh_room_encryption(room, account_id))
        .await
        .map_err(send_rejected)?;
    let is_media = attachment.is_some();
    let has_uploads = is_media || message.previews.iter().any(|p| p.image.is_some());
    use futures_util::{FutureExt, StreamExt, TryStreamExt};
    // At most two uploads per send run at once. Consume the owned bytes;
    // avoid cloning up to 16 MiB while preserving input card order.
    let entries = clock
        .run(
            futures_util::stream::iter(message.previews)
                .map(|preview| preview_entry(room, preview, encrypted, &clock.refusals).boxed())
                .buffered(2)
                .try_collect::<Vec<_>>(),
        )
        .await
        .map_err(send_rejected)?;
    let media = if let Some((send, mime)) = attachment {
        let (attachment, source) = upload_original(room, send, &mime, encrypted, &clock).await?;
        validate_preview_media_source(&source)?;
        let info = attachment_info(&attachment)?;
        let MediaAttachment {
            kind,
            filename,
            thumbnail,
            ..
        } = attachment;
        let thumbnail = upload_attachment_thumbnail(room, kind, thumbnail, encrypted, &clock).await;
        clock.start_event();
        let caption = (!message.body.is_empty()).then(|| match message.formatted {
            Some(f) => TextMessageEventContent::html(message.body, f.body),
            None => TextMessageEventContent::plain(message.body),
        });
        Some(RoomMessageEventContent::new(media_message_type(
            kind, filename, &mime, source, info, caption, thumbnail,
        )))
    } else {
        None
    };
    let content = clock
        .run(async {
            let mut content = match media {
                Some(media) => serde_json::to_value(
                    media_content_with_relation(room, media, message.relation).await?,
                )
                .map_err(|_| GatewayError::Invalid("invalid media metadata".into()))?,
                None => {
                    link_preview::text_content(message.body, message.formatted, message.relation)
                }
            };
            link_preview::install_previews(&mut content, entries);
            // Preflight reserves are conservative, but validate actual SDK fields
            // too. If they exceed the reserve, reject the parent event and accept
            // that already-uploaded Matrix objects can remain orphaned; staged
            // originals are released for explicit correction/retry by the caller.
            // A thumbnail is the exception: it is dropped rather than fail the send.
            check_preview_content(room.room_id(), &mut content)?;
            // Do not send plaintext thumbnail references after a concurrent room
            // encryption upgrade. The next explicit attempt will reupload them.
            if has_uploads && !encrypted && fresh_room_encryption(room, account_id).await? {
                return Err(GatewayError::Invalid(
                    "room encryption changed; review and retry the send".into(),
                ));
            }
            Ok(content)
        })
        .await
        .map_err(send_rejected)?;
    let mut send = room.send_raw("m.room.message", content);
    if let Some(txn_id) = txn_id {
        if !is_media {
            send = send.with_transaction_id(&OwnedTransactionId::from(txn_id));
            return send_receipted_event(room, account_id, send, &clock).await;
        }
        send = send.with_transaction_id(&media_transaction_id(room.room_id(), txn_id));
    }
    clock
        .run(async { send.await.map_err(map_preview_send_err(account_id, room)) })
        .await
}

/// [`link_preview::check_content`](axon_core::link_preview::check_content) for
/// a preview-aware media event, with the thumbnail best-effort as everywhere
/// else (ADR 0142 section 6): preflight reserves room for the media fields
/// but not for a thumbnail's, so when the event is over the limit with its
/// thumbnail, the thumbnail is dropped and the event checked again. An event
/// that is over without it still fails.
pub(crate) fn check_preview_content(
    room_id: &RoomId,
    content: &mut Value,
) -> Result<(), GatewayError> {
    use axon_core::link_preview::check_content;
    if check_content(content).is_err() {
        if let Some(info) = content.get_mut("info").and_then(Value::as_object_mut) {
            let dropped = ["thumbnail_url", "thumbnail_file", "thumbnail_info"]
                .iter()
                .filter(|key| info.remove(**key).is_some())
                .count();
            if dropped > 0 {
                tracing::warn!(%room_id, error_kind = "too_large", "media thumbnail dropped: the event is too large with it");
            }
        }
    }
    check_content(content).map_err(preview_validation_error)
}

/// How long each step of a media send may take (ADR 0142 section 8).
///
/// A send with an attachment runs three steps, each under its own bound:
///
/// 1. [`upload`](Self::upload): resolving the room, checking its encryption,
///    uploading any preview images, and uploading the original. Image
///    inspection runs alongside the upload under its own 5 s, and is given up
///    at this step's deadline (see [`upload_original`]).
/// 2. [`thumbnail`](Self::thumbnail): the thumbnail's upload, best-effort.
/// 3. [`event`](Self::event): looking up the replied-to event, a plaintext
///    room's second encryption check, and sending the event.
///
/// With the defaults that is 60 s, 10 s and 30 s, and the API's 5 s for a
/// client thumbnail comes before them all: 105 s, plus up to 5 s waiting for
/// a preview slot when the request carries `url_previews`. A client must wait
/// longer than that, and send a `txn_id`, or a send that succeeds after it
/// has given up is posted again by its retry. The web client does both from
/// pull request 1281 (issue 24: 115 s, with a 5 s margin), which is why these
/// bounds ship after it and not before. A client that gives up sooner, such
/// as the TUI (issue 1212) or a web client from before 1281, can see a late
/// success.
///
/// A text send with link previews has no attachment and keeps one budget,
/// [`upload`](Self::upload), for everything: the web client waits for that
/// alone, and sends no `txn_id` with a text send (issue 1223).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaSendBounds {
    /// Everything up to and including the original's upload
    /// (`media.upstream_upload_timeout_secs`), or a text send's whole send.
    pub upload: std::time::Duration,
    /// The thumbnail upload. When it runs out, the event goes without one.
    pub thumbnail: std::time::Duration,
    /// Building and sending an attachment's event
    /// (`sync.send_mutation_timeout_secs`), as for a text send.
    pub event: std::time::Duration,
}

impl MediaSendBounds {
    /// A thumbnail upload's bound (ADR 0142 section 6): tens of KiB, so ten
    /// seconds is long even on a slow link.
    pub const THUMBNAIL_UPLOAD: std::time::Duration = std::time::Duration::from_secs(10);
}

/// The clock one media send runs against: [`MediaSendBounds::upload`] from
/// the start, then, for an attachment, [`MediaSendBounds::event`] from
/// [`start_event`](Self::start_event). The thumbnail upload between them
/// runs under its own bound and is charged to neither.
pub(crate) struct MediaClock {
    deadline: tokio::time::Instant,
    /// The bound `deadline` was set from, for the timeout's message.
    limit: std::time::Duration,
    bounds: MediaSendBounds,
    /// Where the send's uploads report a refusal as too large. Records
    /// nothing unless [`recording`](Self::recording) set it.
    refusals: UploadRefusals,
    /// How the original is uploaded: the gateway's, or the defaults.
    originals: OriginalUploads,
}

impl MediaClock {
    fn for_message(timeout: Duration) -> Self {
        Self::start(MediaSendBounds {
            upload: timeout,
            thumbnail: Duration::ZERO,
            event: timeout,
        })
    }

    pub(crate) fn start(bounds: MediaSendBounds) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + bounds.upload,
            limit: bounds.upload,
            bounds,
            refusals: UploadRefusals::default(),
            originals: OriginalUploads::default(),
        }
    }

    /// Upload the original with `originals`, the configured transport and
    /// limits.
    pub(crate) fn uploading_with(mut self, originals: OriginalUploads) -> Self {
        self.originals = originals;
        self
    }

    /// Report the send's upload refusals to `refusals`.
    pub(crate) fn recording(mut self, refusals: UploadRefusals) -> Self {
        self.refusals = refusals;
        self
    }

    /// Start the event step's own bound, once the original and any
    /// thumbnail have uploaded. What is left of the upload step's bound does
    /// not carry over: each step gets exactly its own.
    fn start_event(&mut self) {
        self.deadline = tokio::time::Instant::now() + self.bounds.event;
        self.limit = self.bounds.event;
    }

    /// Run part of the send against the current step's bound. Running out is
    /// a [`GatewayError::Timeout`], a `504`: the homeserver may still finish
    /// it.
    async fn run<T>(
        &self,
        fut: impl std::future::Future<Output = Result<T, GatewayError>>,
    ) -> Result<T, GatewayError> {
        tokio::time::timeout_at(self.deadline, fut)
            .await
            .map_err(|_| {
                GatewayError::Timeout(format!(
                    "media send timed out after {}s",
                    self.limit.as_secs()
                ))
            })?
    }

    /// Upload a thumbnail under its own bound, between the upload and event
    /// steps, so a slow thumbnail costs only itself.
    async fn thumbnail(
        &self,
        room: &Room,
        thumbnail: axon_core::MediaThumbnail,
        encrypted: bool,
    ) -> Option<(MediaSource, Box<ThumbnailInfo>)> {
        upload_thumbnail(
            room,
            thumbnail,
            encrypted,
            self.bounds.thumbnail,
            &self.refusals,
        )
        .await
    }
}

fn media_transaction_id(room_id: &RoomId, txn_id: &str) -> OwnedTransactionId {
    axon_core::media::media_transaction_id(room_id.as_str(), txn_id).into()
}

/// Upload a thumbnail on a best-effort basis (ADR 0142 section 6): a
/// rejected, failed or slow upload returns `None`, logged with an
/// `error_kind`, and the event goes without a thumbnail. Encrypted when the
/// original is.
pub(crate) async fn upload_thumbnail(
    room: &Room,
    thumbnail: axon_core::MediaThumbnail,
    encrypted: bool,
    limit: std::time::Duration,
    refusals: &UploadRefusals,
) -> Option<(MediaSource, Box<ThumbnailInfo>)> {
    let room_id = room.room_id();
    let Ok(mimetype) = thumbnail.mimetype.parse::<mime::Mime>() else {
        tracing::warn!(%room_id, error_kind = "invalid_mimetype", "media thumbnail dropped");
        return None;
    };
    let mut info = ThumbnailInfo::new();
    info.width = Some(UInt::from(thumbnail.width));
    info.height = Some(UInt::from(thumbnail.height));
    info.size = UInt::new(thumbnail.bytes.len() as u64);
    info.mimetype = Some(thumbnail.mimetype);
    let upload =
        upload_media_source_with_encryption(room, &mimetype, thumbnail.bytes, encrypted, refusals);
    match tokio::time::timeout(limit, upload).await {
        Ok(Ok(source)) => Some((source, Box::new(info))),
        Ok(Err(error)) => {
            let error_kind = match error {
                GatewayError::Timeout(_) => "timeout",
                GatewayError::EventTooLarge => "too_large",
                GatewayError::UploadTooLarge(_) => "upload_too_large",
                _ => "upload_failed",
            };
            tracing::warn!(%room_id, error_kind, "media thumbnail upload failed; sending without it");
            None
        }
        Err(_) => {
            tracing::warn!(%room_id, error_kind = "timeout", timeout_secs = limit.as_secs(), "media thumbnail upload timed out; sending without it");
            None
        }
    }
}

/// Upload the original while the server inspects the staged image, both
/// within the upload step's bound. Inspection also has its own 5 s, so a slow
/// decoder cannot fail the send: when the upload has finished and inspection
/// is still running at the step's deadline, the send goes on without what
/// inspection would have added (dimensions, a generated thumbnail). Inspection
/// starts with the upload, so that needs an upload that began in the bound's
/// last 5 s and still finished before its deadline. The cutoff keeps the
/// step, and so the whole send, inside ADR 0142 section 8's sum.
async fn upload_original(
    room: &Room,
    send: MediaSend,
    content_type: &mime::Mime,
    encrypted: bool,
    clock: &MediaClock,
) -> Result<(MediaAttachment, MediaSource), GatewayError> {
    let MediaSend {
        mut attachment,
        image,
    } = send;
    // Streamed from its staging file (ADR 0143 section 4); the attachment
    // keeps only its metadata.
    let body = std::mem::replace(&mut attachment.body, AttachmentBody::Bytes(Vec::new()));
    let original = media_upload::Original::new(body, attachment.size_bytes);
    let client = room.client();
    let upload = clock.run(clock.originals.upload(
        &client,
        &original,
        content_type,
        &attachment.filename,
        encrypted,
        &clock.refusals,
    ));
    let source = if let Some(image) = image {
        let deadline = clock.deadline;
        let started = tokio::time::Instant::now();
        // When the upload ended, so a cut-off inspection can say how long it
        // ran past it. A `OnceLock` because the send future must be `Send`.
        let uploaded_at = std::sync::OnceLock::<tokio::time::Instant>::new();
        let upload = async {
            let source = upload.await?;
            let _ = uploaded_at.set(tokio::time::Instant::now());
            Ok::<_, GatewayError>(source)
        };
        let inspect = async {
            Ok(tokio::time::timeout_at(deadline, image)
                .await
                .unwrap_or_else(|_| {
                    let upload_ms = uploaded_at.get().map(|at| (*at - started).as_millis());
                    tracing::warn!(
                        room_id = %room.room_id(),
                        error_kind = "inspection_past_upload_bound",
                        inspection_ms = started.elapsed().as_millis(),
                        upload_ms,
                        "image inspection outlasted the upload step; sending without its metadata"
                    );
                    axon_core::SendImageMetadata::default()
                }))
        };
        let (metadata, source) = tokio::try_join!(inspect, upload)?;
        metadata.apply(&mut attachment);
        source
    } else {
        upload.await?
    };
    Ok((attachment, source))
}

async fn upload_attachment_thumbnail(
    room: &Room,
    kind: MediaSendKind,
    thumbnail: Option<axon_core::MediaThumbnail>,
    encrypted: bool,
    clock: &MediaClock,
) -> Option<(MediaSource, Box<ThumbnailInfo>)> {
    // The API refuses thumbnails for audio. An unusual MXC URI from the
    // homeserver costs only the thumbnail, including on preview-aware sends.
    let thumbnail = thumbnail.filter(|_| kind != MediaSendKind::Audio)?;
    clock
        .thumbnail(room, thumbnail, encrypted)
        .await
        .filter(|(source, _)| validate_preview_media_source(source).is_ok())
}

/// [`SdkGateway::send_media`] once the room is resolved: the one hand-built
/// send for every media event (ADR 0142 section 6).
///
/// It does what `Room::send_attachment` did for the options Axon used, step
/// by step, so a thumbnail can be best-effort: the SDK uploads the original
/// and the thumbnail together and fails the whole send when either fails.
/// A reply goes through `Room::make_reply_event`, which `send_attachment`
/// calls itself. A thread member (`thread_root` without `reply_to`) gets
/// `Thread::without_fallback`, with no `m.in_reply_to`, so other clients do
/// not render it as a reply to the root (#266).
///
/// Everything the request can get wrong, the relation and the kind's type
/// included, is checked before anything is uploaded.
async fn send_media_in_room(
    (room, account_id): (&Room, Uuid),
    send: MediaSend,
    caption: Option<&str>,
    formatted: Option<Formatted<'_>>,
    relation: Relation<'_>,
    txn_id: Option<&str>,
    mut clock: MediaClock,
) -> Result<SendMessageLikeEventResult, GatewayError> {
    let attachment = &send.attachment;
    let content_type = effective_mime(attachment.kind, attachment.content_type.as_deref())?;
    attachment_info(attachment)?;
    attachment_reply(relation)?;
    thread_member_root(relation)?;
    let caption = caption.map(|caption| match formatted {
        Some(f) => TextMessageEventContent::html(caption, f.body),
        None => TextMessageEventContent::plain(caption),
    });
    ensure_joined(room)?;
    let encrypted = clock.run(fresh_room_encryption(room, account_id)).await?;
    let (attachment, source) =
        upload_original(room, send, &content_type, encrypted, &clock).await?;
    let info = attachment_info(&attachment)?;
    let MediaAttachment {
        kind,
        filename,
        thumbnail,
        ..
    } = attachment;
    let thumbnail = upload_attachment_thumbnail(room, kind, thumbnail, encrypted, &clock).await;
    clock.start_event();
    let msg_type = media_message_type(
        kind,
        filename,
        &content_type,
        source,
        info,
        caption,
        thumbnail,
    );
    clock
        .run(async {
            let content =
                media_content_with_relation(room, RoomMessageEventContent::new(msg_type), relation)
                    .await?;
            if !encrypted && fresh_room_encryption(room, account_id).await? {
                return Err(GatewayError::Invalid(
                    "room encryption changed; review and retry the send".into(),
                ));
            }
            let mut send = room.send(content);
            if let Some(txn_id) = txn_id {
                send = send.with_transaction_id(media_transaction_id(room.room_id(), txn_id));
            }
            send.await.map_err(map_send_err(account_id, room))
        })
        .await
}

/// The content of the `m.room.message` an edit replaces, from the fetched
/// (and, where possible, decrypted) original. Anything that is not an original
/// room message is refused as a `400`: sending a replacement for it would
/// either be ignored or change what the original *is*.
fn editable_message_content(
    raw: &Raw<AnySyncTimelineEvent>,
) -> Result<RoomMessageEventContent, GatewayError> {
    let event = raw
        .deserialize()
        .map_err(|e| GatewayError::Invalid(format!("original event is malformed: {e}")))?;
    match event {
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Original(original),
        )) => Ok(original.content),
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncMessageLikeEvent::Redacted(_),
        )) => Err(GatewayError::Invalid(
            "cannot edit a redacted message".to_owned(),
        )),
        // Still `m.room.encrypted` after the fetch: this device has no key for
        // it, so its msgtype and media are unknown and no faithful replacement
        // can be built.
        AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(_)) => Err(
            GatewayError::Invalid("cannot edit a message that could not be decrypted".to_owned()),
        ),
        other => Err(GatewayError::Invalid(format!(
            "cannot edit a {} event",
            other.event_type()
        ))),
    }
}

/// Build the `m.replace` content for an edit of `original` (issue #401).
///
/// The replacement keeps the original's `msgtype`. The spec allows a
/// replacement to change it, but Axon's store deliberately applies only
/// same-type edits (`TIMELINE_SELECT` in `axon-store`), and a text replacement
/// of an image would discard the image for every client that does apply it.
///
/// * `m.text` / `m.notice` / `m.emote`: `body` (and `formatted`) become the new
///   text.
/// * `m.image` / `m.file` / `m.audio` / `m.video`: the media, `info`, and
///   filename are kept and only the caption changes, following matrix-sdk's
///   `update_media_caption` (crate-private in 0.18, so mirrored here) and the
///   MSC2530 rules in [`set_media_caption`].
/// * Anything else (locations, verification requests, custom msgtypes) is
///   refused rather than replaced with a lossy approximation.
///
/// Ruma's `make_replacement` then wraps it: `m.new_content` gets the content
/// as-is, and the top-level fallback is the same content with a `* ` body
/// prefix — the shape matrix-rust-sdk (Element X) sends.
fn replacement_content(
    original: RoomMessageEventContent,
    target_id: OwnedEventId,
    body: &str,
    formatted: Option<Formatted<'_>>,
) -> Result<RoomMessageEventContent, GatewayError> {
    let msgtype = match original.msgtype {
        MessageType::Text(_) => MessageType::Text(match formatted {
            Some(f) => TextMessageEventContent::html(body, f.body),
            None => TextMessageEventContent::plain(body),
        }),
        MessageType::Notice(_) => MessageType::Notice(match formatted {
            Some(f) => NoticeMessageEventContent::html(body, f.body),
            None => NoticeMessageEventContent::plain(body),
        }),
        MessageType::Emote(_) => MessageType::Emote(match formatted {
            Some(f) => EmoteMessageEventContent::html(body, f.body),
            None => EmoteMessageEventContent::plain(body),
        }),
        MessageType::Image(mut media) => {
            media.formatted =
                set_media_caption(&mut media.body, &mut media.filename, body, formatted);
            MessageType::Image(media)
        }
        MessageType::File(mut media) => {
            media.formatted =
                set_media_caption(&mut media.body, &mut media.filename, body, formatted);
            MessageType::File(media)
        }
        MessageType::Audio(mut media) => {
            media.formatted =
                set_media_caption(&mut media.body, &mut media.filename, body, formatted);
            MessageType::Audio(media)
        }
        MessageType::Video(mut media) => {
            media.formatted =
                set_media_caption(&mut media.body, &mut media.filename, body, formatted);
            MessageType::Video(media)
        }
        other => {
            return Err(GatewayError::Invalid(format!(
                "editing {} messages is not supported",
                other.msgtype()
            )))
        }
    };

    // The original's mentions are handed to `make_replacement` for parity with
    // matrix-sdk's own edit path, but they are inert here: Ruma only consults
    // them to filter *new* mentions out of the fallback, and this replacement
    // sets none (Axon's edit API carries no mentions). So neither the fallback
    // nor `m.new_content` gets an `m.mentions`, exactly as before this change.
    let mut content = RoomMessageEventContentWithoutRelation::new(msgtype)
        .make_replacement(ReplacementMetadata::new(target_id, original.mentions));

    // `make_replacement` gives a text-like fallback an HTML body even when the
    // edit has none, so a plain edit's fallback would carry `formatted_body:
    // "* "` — which a client that prefers HTML and does not understand edits
    // renders as a bare asterisk. Drop it; `m.new_content` is unaffected.
    if formatted.is_none() {
        match &mut content.msgtype {
            MessageType::Text(text) => text.formatted = None,
            MessageType::Notice(notice) => notice.formatted = None,
            MessageType::Emote(emote) => emote.formatted = None,
            _ => {}
        }
    }
    Ok(content)
}

/// Replace a media message's caption in place (MSC2530) and return its new
/// formatted caption.
///
/// The filename is pinned first — `filename` if set, else `body`, which is
/// where an uncaptioned message keeps it. Then an empty caption, or one equal
/// to the filename, *removes* the caption: `body` goes back to the filename and
/// `filename` is unset, since `filename == body` already means "no caption".
/// Otherwise the caption becomes `body` and the filename moves to `filename`;
/// skipping that move on an uncaptioned message is what would make its new
/// caption read as the file's name.
fn set_media_caption(
    body_field: &mut String,
    filename_field: &mut Option<String>,
    caption: &str,
    formatted: Option<Formatted<'_>>,
) -> Option<FormattedBody> {
    let filename = filename_field
        .take()
        .unwrap_or_else(|| std::mem::take(body_field));
    if caption.is_empty() || caption == filename {
        *body_field = filename;
        return None;
    }
    *body_field = caption.to_owned();
    *filename_field = Some(filename);
    formatted.map(|f| FormattedBody::html(f.body))
}

pub(crate) fn message_relates_to(relation: Relation<'_>) -> Result<Option<Value>, GatewayError> {
    if let Some(id) = relation.reply_to {
        EventId::parse(id).map_err(|e| GatewayError::Invalid(format!("reply_to: {e}")))?;
    }
    if let Some(id) = relation.thread_root {
        EventId::parse(id).map_err(|e| GatewayError::Invalid(format!("thread_root: {e}")))?;
    }

    Ok(axon_core::link_preview::relation_content(relation))
}

fn sticker_content(
    sticker: &axon_core::image_pack::Sticker,
    relation: Relation<'_>,
) -> Result<Value, GatewayError> {
    if !sticker.validate() {
        return Err(GatewayError::Invalid("invalid sticker".into()));
    }
    let mut content = json!({"body":sticker.body,"url":sticker.url,"info":axon_core::image_pack::sticker_info(&sticker.info).expect("validated info")});
    if let Some(relation) = message_relates_to(relation)? {
        content["m.relates_to"] = relation;
    }
    Ok(content)
}

/// Per-`(account_id, room_id)` lock guarding [`SdkGateway::set_power_levels`]'s
/// read-modify-send sequence (ADR 0068, M19e review). Without this, two
/// concurrent writers to the same room's power levels each read the same
/// pre-change snapshot via `room.power_levels()`, evaluate
/// [`check_self_demotion_guardrail`] against their own now-divergent
/// in-memory copy, and can both pass even though the combined effect strands
/// someone — whichever `send_state_event` lands second silently overwrites
/// the whole event (there is no per-field merge on the wire), losing the
/// earlier write too. Mirrors [`ClientManager`]'s per-account `Slot`
/// (`manager.rs`) and the lifecycle layer's `IdentityLock` (`lifecycle.rs`):
/// the outer [`Mutex`] is held only to fetch/insert a lock, the actual
/// critical section is held under the returned async mutex, so concurrent
/// writers to *different* rooms never block each other.
type PowerLevelLock = Arc<AsyncMutex<()>>;
type PowerLevelLocks = Arc<Mutex<HashMap<(Uuid, String), PowerLevelLock>>>;

/// One lock per account for edits to its `m.direct` map, which are each a
/// read, a change and a write of the whole value (see
/// [`direct_rooms`](crate::direct_rooms)). Taken by
/// [`SdkGateway::set_direct`] and by the calls that create a direct message,
/// whose SDK helpers edit the same map. Not covered: matrix-sdk also edits it
/// while joining an invited direct message and while forgetting one, from the
/// copy sync last delivered.
type DirectLocks = Arc<Mutex<HashMap<Uuid, Arc<AsyncMutex<()>>>>>;

/// The locks image-pack writes take (ADR 0156 sections 2, 5 and 6). Each
/// guards a read, a change and a write of a whole event. Where a call takes
/// more than one, it takes them in this order.
#[derive(Clone, Default)]
struct ImagePackLocks {
    /// By account: making or enabling a pack that will take a place in its
    /// enabled list, from checking that there is one until it is taken. This
    /// also covers choosing or creating the room for its own packs.
    enabling: KeyedLocks<Uuid>,
    /// By room and state key, whichever account is editing.
    pack: KeyedLocks<(String, String)>,
    /// By account: its two lists of enabled packs.
    enabled: KeyedLocks<Uuid>,
}

/// An async lock for each key that is in use. Keys come from requests, so they
/// are not kept.
#[derive(Clone)]
struct KeyedLocks<K>(Arc<Mutex<HashMap<K, Arc<AsyncMutex<()>>>>>);

impl<K> Default for KeyedLocks<K> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<K: std::hash::Hash + Eq> KeyedLocks<K> {
    async fn lock(&self, key: K) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock().expect("keyed lock map poisoned");
            // Whoever holds or awaits a lock has a clone of it, and clones are
            // made only under the map's own lock.
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry(key).or_default().clone()
        };
        lock.lock_owned().await
    }
}

/// What [`SdkGateway::leave`] managed to establish about the membership.
///
/// Every variant is a success as far as the client is concerned — the request
/// stands — but [`Unconfirmed`](LeaveOutcome::Unconfirmed) is not evidence
/// about the room, so callers must not drive destructive local bookkeeping
/// (such as dropping the `room_invites` row) off it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveOutcome {
    /// The homeserver accepted the leave, or the SDK's own `Room::leave` did.
    Left,
    /// The homeserver accepted the leave of a room the SDK does not know. Sync
    /// may never report it, so the caller follows up with
    /// [`SdkGateway::record_unsynced_departure`]. That is a separate call so
    /// that it cannot use up the leave's own deadline.
    LeftUnsynced,
    /// The homeserver answered `404` with `M_NOT_FOUND`/`M_UNKNOWN`: it does
    /// not know this room. There is no membership left to confirm, so this is
    /// positive evidence the invite is dead and callers may tear down local
    /// bookkeeping for it — the case ADR 0091 could not clear (ADR 0094).
    Gone,
    /// The homeserver answered `M_FORBIDDEN` — or `M_NOT_FOUND`/`M_UNKNOWN`
    /// on something other than a `404`, which does not identify the room the
    /// way [`Gone`](LeaveOutcome::Gone) does. Most often that means "not in
    /// that room" — already left, invite withdrawn, or the server no longer
    /// resolves it — but `M_FORBIDDEN` is also what a server ACL returns, and
    /// without a local [`Room`] there is nothing to tell them apart. Treat the
    /// membership as unknown until sync says otherwise.
    Unconfirmed,
}

/// What [`SdkGateway::store_departure`] did with the homeserver's membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DepartureRecord {
    /// The stored membership is now the homeserver's leave or ban.
    Stored,
    /// The homeserver reports a leave or ban, but the write changed nothing:
    /// it was already stored, or the stored membership has a later timestamp.
    Unchanged,
    /// The homeserver's current membership is not a leave or ban.
    NotDeparted,
}

/// Sends Matrix message-like events on behalf of an account, routed through that
/// account's SDK client. Cheap to [`Clone`] (every field is a handle).
#[derive(Clone)]
pub struct SdkGateway {
    manager: ClientManager,
    /// Event-store handle, used by
    /// [`SdkGateway::note_room_reachability`] to record what a room-scoped send
    /// revealed about whether the homeserver still serves the room (ADR 0090),
    /// and by `set_tag` / `remove_tag` to upsert the local `m.tag` row so
    /// `GET /v1/rooms` is immediately correct (ADR 0103).
    store: Store,
    /// Producer end of the live-event bus, so a write-path `m.tag` upsert can
    /// fan out `account_data.changed` the same way sync ingest does.
    live_tx: broadcast::Sender<LiveFrame>,
    power_level_locks: PowerLevelLocks,
    direct_locks: DirectLocks,
    image_pack_locks: ImagePackLocks,
    /// How media sends upload their originals (ADR 0143 section 4).
    originals: OriginalUploads,
}

impl SdkGateway {
    /// Build a gateway over a client manager. Constructed by the sync engine and
    /// exposed via [`SyncEngine::gateway`](crate::SyncEngine::gateway).
    pub(crate) fn new(
        manager: ClientManager,
        store: Store,
        live_tx: broadcast::Sender<LiveFrame>,
    ) -> Self {
        Self {
            manager,
            store,
            live_tx,
            power_level_locks: Arc::new(Mutex::new(HashMap::new())),
            direct_locks: Arc::new(Mutex::new(HashMap::new())),
            image_pack_locks: ImagePackLocks::default(),
            originals: OriginalUploads::default(),
        }
    }

    /// Upload media sends' originals with `originals`, built from the
    /// server's `media` settings, rather than the defaults.
    pub fn with_original_uploads(mut self, originals: OriginalUploads) -> Self {
        self.originals = originals;
        self
    }

    /// Start a call a user is waiting on for `account_id` (ADR 0122 decision
    /// 1). The API adapter bounds it with its own timeout and finishes it with
    /// the result, so a homeserver that stops answering, or fails under load,
    /// slows axon's background requests first. Reads only the cached client,
    /// so it never connects or waits: a call that connects the client itself
    /// is not reported. That is logged at debug, so how often a reconnect
    /// hides a call from the gate can be measured.
    pub fn interactive_call(&self, account_id: Uuid) -> InteractiveCall {
        match self.manager.cached(account_id) {
            Some(client) => self
                .manager
                .homeserver_gates()
                .interactive_call(&client.homeserver()),
            None => {
                tracing::debug!(
                    %account_id,
                    "no connected client: this call will not report to the homeserver gate"
                );
                InteractiveCall::default()
            }
        }
    }

    /// Fetch (or create) the per-room power-level lock for `(account_id,
    /// room_id)`. See [`PowerLevelLocks`] for why this exists. The map grows
    /// unbounded — one entry per room ever written to — the same accepted
    /// tradeoff `lifecycle::lock_for`'s `IdentityLocks` makes: nothing here
    /// owns room-departure bookkeeping, so pruning isn't this gateway's job,
    /// and the leak is one small entry per distinct room.
    fn power_level_lock(&self, account_id: Uuid, room_id: &str) -> PowerLevelLock {
        let key = (account_id, room_id.to_owned());
        let mut map = self
            .power_level_locks
            .lock()
            .expect("power-level lock map poisoned");
        map.entry(key).or_default().clone()
    }

    /// The account's `m.direct` lock. See [`DirectLocks`].
    fn direct_lock(&self, account_id: Uuid) -> Arc<AsyncMutex<()>> {
        self.direct_locks
            .lock()
            .expect("m.direct lock map poisoned")
            .entry(account_id)
            .or_default()
            .clone()
    }

    /// Where `account_id`'s media uploads through `client` report a refusal
    /// as too large.
    fn upload_refusals<T>(&self, account_id: Uuid, client: &ClientRequest<T>) -> UploadRefusals {
        UploadRefusals::for_client(self.manager.upload_limit_cache(), account_id, client)
    }

    /// Resolve the joined [`Room`] for `(account_id, room_id)`, connecting the
    /// account's client on demand. A malformed room id is a `400`-class
    /// [`GatewayError::Invalid`]; a room the client doesn't know is a `404`-class
    /// [`GatewayError::RoomNotFound`].
    async fn room(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<ClientRequest<Room>, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let parsed =
            RoomId::parse(room_id).map_err(|e| GatewayError::Invalid(format!("room id: {e}")))?;
        client
            .room(&parsed)
            .ok_or_else(|| GatewayError::RoomNotFound(room_id.to_owned()))
    }

    async fn finish_outgoing_send(
        &self,
        account_id: Uuid,
        room: &Room,
        sent: SendMessageLikeEventResult,
        has_explicit_transaction: bool,
    ) -> String {
        let event_id = sent.response.event_id;
        let Some(report) = sent.room_key_withheld else {
            return event_id.to_string();
        };
        let room_id = room.room_id();
        if has_explicit_transaction {
            // Matrix can return the event ID of an earlier attempt. A fresh
            // local key-sharing decision belongs to the returned event only if
            // the homeserver kept this attempt's ciphertext.
            let Some(ciphertext) = sent.withheld_transaction_ciphertext else {
                return event_id.to_string();
            };
            let request = get_room_event::v3::Request::new(room_id.to_owned(), event_id.clone());
            let event = tokio::time::timeout(Duration::from_millis(750), async {
                room.client().send(request).await
            })
            .await;
            let event = match event {
                Ok(Ok(event)) => event,
                Ok(Err(error)) => {
                    let status = error
                        .as_client_api_error()
                        .map(|error| error.status_code.as_u16());
                    tracing::warn!(%account_id, %room_id, %event_id, status, "event lookup failed for outbound key report");
                    return event_id.to_string();
                }
                Err(_) => {
                    tracing::warn!(%account_id, %room_id, %event_id, "event lookup timed out for outbound key report");
                    return event_id.to_string();
                }
            };
            let content = event.event.get_field::<Value>("content").ok().flatten();
            let Some(returned_ciphertext) = content
                .as_ref()
                .and_then(|content| content.get("ciphertext"))
                .and_then(Value::as_str)
            else {
                tracing::warn!(%account_id, %room_id, %event_id, "event lookup returned no ciphertext for outbound key report");
                return event_id.to_string();
            };
            if returned_ciphertext != ciphertext {
                tracing::debug!(%account_id, %room_id, %event_id, "no ciphertext match for outbound key report");
                return event_id.to_string();
            }
        }
        let counts = (
            i64::try_from(report.device_count).unwrap_or(i64::MAX),
            i64::try_from(report.user_count).unwrap_or(i64::MAX),
        );
        let write = tokio::time::timeout(
            Duration::from_millis(250),
            self.store.record_outgoing_room_key_withheld(
                account_id,
                room_id.as_str(),
                event_id.as_str(),
                counts,
            ),
        )
        .await;
        if !matches!(&write, Ok(Ok(()))) {
            tracing::warn!(%account_id, %room_id, %event_id, result = ?write, "could not record outbound key report");
        }
        event_id.to_string()
    }

    /// Send an `m.room.message`. `body` is the plain-text content; `formatted`,
    /// when present, adds the rich-text rendering (`format` + `formatted_body`).
    /// `relation`, when set, attaches an `m.relates_to` (a reply and/or thread
    /// membership). Returns the new event id.
    pub async fn send_with_previews(
        &self,
        account_id: Uuid,
        room_id: &str,
        message: axon_core::link_preview::PreviewSend<'_>,
        attachment: Option<MediaSend>,
        txn_id: Option<&str>,
        bounds: MediaSendBounds,
    ) -> Result<String, GatewayError> {
        use futures_util::FutureExt;
        // The upload step's bound starts before the room is resolved, as the
        // adapter's single timeout did.
        let clock = MediaClock::start(bounds).uploading_with(self.originals.clone());
        let room = clock
            .run(self.room(account_id, room_id))
            .await
            .map_err(send_rejected)?;
        let clock = clock.recording(self.upload_refusals(account_id, &room));
        // Boxed as a trait object: the send future is deep enough that,
        // nested once more inside the server's adapter, proving it `Send`
        // overflows the compiler's recursion limit.
        let sent =
            send_with_previews_in_room(&room, account_id, message, attachment, txn_id, clock)
                .boxed()
                .await?;
        Ok(self
            .finish_outgoing_send(account_id, &room, sent, txn_id.is_some())
            .await)
    }

    pub async fn send_message(
        &self,
        account_id: Uuid,
        room_id: &str,
        body: &str,
        formatted: Option<Formatted<'_>>,
        relation: Relation<'_>,
        tracked: Option<(&str, Duration)>,
    ) -> Result<String, GatewayError> {
        if let Some((txn, timeout)) = tracked {
            let clock = MediaClock::for_message(timeout);
            let room = clock
                .run(self.room(account_id, room_id))
                .await
                .map_err(send_rejected)?;
            message_relates_to(relation)?;
            let content = axon_core::link_preview::text_content(body, formatted, relation);
            let send = room
                .send_raw("m.room.message", content)
                .with_transaction_id(&OwnedTransactionId::from(txn));
            let sent = send_receipted_event(&room, account_id, send, &clock).await?;
            return Ok(self
                .finish_outgoing_send(account_id, &room, sent, true)
                .await);
        }

        let room = self.room(account_id, room_id).await?;
        // Plain, unrelated message: use the typed constructor. `format` is
        // validated to `org.matrix.custom.html` at the API boundary, so
        // `text_html` carries it faithfully.
        if !relation.is_some() {
            let content = match formatted {
                None => RoomMessageEventContent::text_plain(body),
                Some(f) => RoomMessageEventContent::text_html(body, f.body),
            };
            let resp = room
                .send(content)
                .await
                .map_err(map_send_err(account_id, &room))?;
            return Ok(self
                .finish_outgoing_send(account_id, &room, resp, false)
                .await);
        }

        // A relation is requested: build a raw envelope with `m.relates_to`,
        // mirroring how `edit` constructs its relation by hand. Validate the
        // referenced event ids up front so a bad id is a clean 400, not a 502.
        message_relates_to(relation)?;
        let content = axon_core::link_preview::text_content(body, formatted, relation);
        let resp = room
            .send_raw("m.room.message", content)
            .await
            .map_err(map_send_err(account_id, &room))?;
        Ok(self
            .finish_outgoing_send(account_id, &room, resp, false)
            .await)
    }

    /// Send a sticker through the SDK's normal encryption-aware event path.
    pub async fn send_sticker(
        &self,
        account_id: Uuid,
        room_id: &str,
        sticker: &axon_core::image_pack::Sticker,
        relation: Relation<'_>,
        tracked: Option<(&str, Duration)>,
    ) -> Result<String, GatewayError> {
        let content = sticker_content(sticker, relation)?;
        self.send_raw_event(account_id, room_id, "m.sticker", content, tracked)
            .await
    }

    /// Send a poll, a vote or the end of a poll (ADR 0155 section 7).
    pub async fn send_poll_event(
        &self,
        account_id: Uuid,
        room_id: &str,
        event: axon_core::poll::Outgoing<'_>,
        tracked: Option<(&str, Duration)>,
    ) -> Result<String, GatewayError> {
        if let axon_core::poll::Outgoing::Start { relation, .. } = event {
            message_relates_to(relation)?;
        }
        let content = event.content();
        axon_core::link_preview::check_content(&content).map_err(preview_validation_error)?;
        self.send_raw_event(account_id, room_id, event.event_type(), content, tracked)
            .await
    }

    /// Send one event through the SDK's encryption-aware path. `tracked` is the
    /// Matrix transaction ID of a send with a receipt, and its deadline.
    async fn send_raw_event(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_type: &str,
        content: Value,
        tracked: Option<(&str, Duration)>,
    ) -> Result<String, GatewayError> {
        if let Some((txn, timeout)) = tracked {
            let clock = MediaClock::for_message(timeout);
            let room = clock
                .run(self.room(account_id, room_id))
                .await
                .map_err(send_rejected)?;
            let send = room
                .send_raw(event_type, content)
                .with_transaction_id(&OwnedTransactionId::from(txn));
            let sent = send_receipted_event(&room, account_id, send, &clock).await?;
            return Ok(self
                .finish_outgoing_send(account_id, &room, sent, true)
                .await);
        }
        let room = self.room(account_id, room_id).await?;
        let sent = room
            .send_raw(event_type, content)
            .await
            .map_err(map_send_err(account_id, &room))?;
        Ok(self
            .finish_outgoing_send(account_id, &room, sent, false)
            .await)
    }

    /// Send a staged media attachment as an `m.image`, `m.file`, `m.video` or
    /// `m.audio`, following its kind (ADR 0142 section 1), with its
    /// dimensions, duration and thumbnail (section 4).
    ///
    /// Every relation shape goes through one hand-built send
    /// ([`send_media_in_room`]) under `bounds` (see [`MediaSendBounds`]): the
    /// original's upload, the thumbnail's and the event each under its own.
    /// `txn_id`, when present, is the client's id for this send;
    /// it becomes the Matrix transaction id, so a retry the homeserver has
    /// already seen returns the first event instead of posting another.
    ///
    /// `formatted`, when present, is the caption's rich-text rendering and is
    /// carried as the event's `format` + `formatted_body` (MSC2530). The API
    /// boundary rejects it without a `caption`; it is ignored if one slips
    /// through, since Matrix only defines formatting for a caption.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_media(
        &self,
        account_id: Uuid,
        room_id: &str,
        attachment: MediaSend,
        caption: Option<&str>,
        formatted: Option<Formatted<'_>>,
        relation: Relation<'_>,
        txn_id: Option<&str>,
        bounds: MediaSendBounds,
    ) -> Result<String, GatewayError> {
        use futures_util::FutureExt;
        let clock = MediaClock::start(bounds).uploading_with(self.originals.clone());
        let room = clock.run(self.room(account_id, room_id)).await?;
        let clock = clock.recording(self.upload_refusals(account_id, &room));
        // Boxed for the same reason as `send_with_previews`.
        let sent = send_media_in_room(
            (&room, account_id),
            attachment,
            caption,
            formatted,
            relation,
            txn_id,
            clock,
        )
        .boxed()
        .await?;
        Ok(self
            .finish_outgoing_send(account_id, &room, sent, txn_id.is_some())
            .await)
    }

    /// Run one attempt of an asynchronous media send (ADR 0143 sections 2
    /// and 4), reporting its progress to `ledger`, which also commits the
    /// dispatch marker before the room event is transmitted.
    ///
    /// The original's upload is bounded only by the uploader's stall and
    /// response deadlines. `bounds.upload` bounds resolving the room, the
    /// encryption lookups and each preview image's upload; `bounds.thumbnail`
    /// the thumbnail's; `bounds.event` building, preparing and sending the
    /// event.
    ///
    /// Never fails: every way an attempt can end is a
    /// [`MediaAttemptOutcome`](axon_core::media_attempt::MediaAttemptOutcome),
    /// and `Failed` only when nothing was stored.
    pub async fn send_media_attempt(
        &self,
        account_id: Uuid,
        room_id: &str,
        attempt: axon_core::media_attempt::MediaAttempt<'_>,
        ledger: Arc<dyn axon_core::media_attempt::MediaSendLedger>,
        bounds: MediaSendBounds,
    ) -> axon_core::media_attempt::MediaAttemptOutcome {
        use crate::media_attempt::{self, Ended};
        use axon_core::media_attempt::{MediaAttemptFailure, MediaAttemptOutcome};
        use futures_util::FutureExt;
        let (send_id, attempt_number) = (attempt.send_id, attempt.attempt);
        let started = std::time::Instant::now();
        let room = match tokio::time::timeout(bounds.upload, self.room(account_id, room_id)).await {
            Ok(Ok(room)) => room,
            Ok(Err(error)) => {
                let failure = media_attempt::gateway_failure(&error);
                tracing::warn!(%account_id, %room_id, %send_id, attempt = attempt_number, error_kind = failure.code, "async media send: could not resolve the room");
                return MediaAttemptOutcome::Failed(failure);
            }
            Err(_) => {
                tracing::warn!(%account_id, %room_id, %send_id, attempt = attempt_number, "async media send: resolving the room timed out");
                return MediaAttemptOutcome::Failed(MediaAttemptFailure::retryable(
                    axon_core::media_attempt::failure_codes::TIMEOUT,
                ));
            }
        };
        let refusals = self.upload_refusals(account_id, &room);
        let ctx = media_attempt::AttemptContext {
            room: &room,
            account_id,
            originals: &self.originals,
            refusals: &refusals,
            bounds,
            ledger,
        };
        // Boxed for the same reason as `send_with_previews`.
        let outcome = match media_attempt::run(&ctx, attempt).boxed().await {
            Ok(sent) => MediaAttemptOutcome::Sent {
                event_id: self
                    .finish_outgoing_send(account_id, &room, sent, true)
                    .await,
            },
            Err(Ended::Failed(failure)) => MediaAttemptOutcome::Failed(failure),
            Err(Ended::Unknown) => MediaAttemptOutcome::OutcomeUnknown,
        };
        tracing::info!(%account_id, %room_id, %send_id, attempt = attempt_number, outcome = ?outcome, elapsed_ms = started.elapsed().as_millis(), "async media send attempt finished");
        outcome
    }

    /// Edit a message by sending an `m.replace` replacement of `event_id`.
    /// Returns the replacement event's id.
    ///
    /// The original is fetched (and decrypted) first, both to enforce
    /// authorship and because a replacement's `m.new_content` stands in for the
    /// *whole* original content: it keeps the original `msgtype`, and for media
    /// it carries the media itself with only the caption changed. See
    /// [`replacement_content`] for the rules.
    ///
    /// Previews follow ADR 0132 section 8: they go in `m.new_content`, with an
    /// explicit `[]` in the top-level fallback. An edit that omits them carries
    /// the message's current previews forward, fitted to the size check; one
    /// that sets them sends that list, copying `keep` entries from the message
    /// and uploading new entries' images.
    pub async fn edit(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        edit: axon_core::edit_preview::PreviewEdit<'_>,
    ) -> Result<String, GatewayError> {
        use axon_core::edit_preview::{self as previews, EditPreview};
        use futures_util::{FutureExt, StreamExt, TryStreamExt};
        let (body, formatted) = (edit.body, edit.formatted);
        let room = self.room(account_id, room_id).await?;
        // Validate the target id up front so a bad id is a clean 400, not a 502.
        let target_id = parse_event_id(event_id)?;

        // A Matrix edit (m.replace) is only valid from the *original author*, but
        // the homeserver does not enforce that — it accepts an m.replace pointing
        // at anyone's event. So we enforce it: fetch the target and refuse to send
        // a forged edit of a message this account didn't write (which would
        // otherwise return 200 and could be rendered by a naive client).
        let target = room.event(&target_id, None).await.map_err(map_sdk_err)?;
        if target.sender().as_deref() != Some(room.own_user_id()) {
            return Err(GatewayError::Forbidden(
                "can only edit your own messages".to_owned(),
            ));
        }

        let original = editable_message_content(target.raw())?;
        // The message as it stands: the store's copy with its latest edit
        // applied, else the original event fetched above. Either can be
        // behind (issue #1107).
        let current_content = match edit.current {
            Some(content) => content,
            None => target
                .raw()
                .get_field::<Value>("content")
                .ok()
                .flatten()
                .unwrap_or(Value::Null),
        };
        let current = previews::current_previews(&current_content);
        let replacement = replacement_content(original, target_id, body, formatted)?;
        let mut content = serde_json::to_value(&replacement)
            .map_err(|_| GatewayError::Invalid("invalid replacement content".into()))?;

        let Some(requested) = edit.previews else {
            // Carry forward. No new media, so no encryption lookup beyond the
            // SDK's own, exactly as an edit without previews.
            let carried =
                previews::carry_forward(current.as_ref(), body, formatted.map(|f| f.body))
                    .and_then(|entries| previews::fit_carried(&content, entries));
            if let Some(entries) = carried {
                previews::install_edit_previews(&mut content, entries);
            }
            let response = room
                .send_raw("m.room.message", content)
                .await
                .map_err(map_send_err(account_id, &room))?;
            return Ok(response.response.event_id.to_string());
        };

        // An explicit list: resolve `keep` entries against the message, and
        // check the size with each new image's reserve before any upload.
        enum Planned {
            Kept(Value),
            New(axon_core::link_preview::LinkPreview),
        }
        let mut planned = Vec::with_capacity(requested.len());
        for preview in requested {
            match preview {
                EditPreview::Keep { matched_url } => {
                    match previews::resolve_keep(current.as_ref(), &matched_url) {
                        Ok(Some(entry)) => planned.push(Planned::Kept(entry)),
                        Ok(None) => {}
                        Err(previews::PreviewsChanged) => {
                            return Err(GatewayError::PreviewsChanged)
                        }
                    }
                }
                EditPreview::New(preview) => planned.push(Planned::New(preview)),
            }
        }
        let reserved = planned
            .iter()
            .map(|p| match p {
                Planned::Kept(entry) => entry.clone(),
                Planned::New(preview) => axon_core::link_preview::reserved_entry(
                    &preview.metadata,
                    preview.image.is_some(),
                ),
            })
            .collect();
        let mut preflight = content.clone();
        previews::install_edit_previews(&mut preflight, reserved);
        previews::check_replacement(&preflight).map_err(preview_validation_error)?;

        ensure_joined(&room)?;
        // As on a send: one fresh lookup even without uploads, since a cached
        // false state could expose the message itself.
        let encrypted = fresh_room_encryption(&room, account_id).await?;
        let has_uploads = planned
            .iter()
            .any(|p| matches!(p, Planned::New(preview) if preview.image.is_some()));
        let refusals = self.upload_refusals(account_id, &room);
        let entries = futures_util::stream::iter(planned)
            .map(|p| {
                let room = &room;
                let refusals = &refusals;
                async move {
                    match p {
                        Planned::Kept(entry) => Ok(entry),
                        Planned::New(preview) => {
                            preview_entry(room, preview, encrypted, refusals).await
                        }
                    }
                }
                .boxed()
            })
            .buffered(2)
            .try_collect::<Vec<_>>()
            .await?;
        previews::install_edit_previews(&mut content, entries);
        previews::check_replacement(&content).map_err(preview_validation_error)?;
        if has_uploads && !encrypted && fresh_room_encryption(&room, account_id).await? {
            return Err(GatewayError::Invalid(
                "room encryption changed; review and retry the edit".into(),
            ));
        }
        let response = room
            .send_raw("m.room.message", content)
            .await
            .map_err(map_preview_send_err(account_id, &room))?;
        Ok(response.response.event_id.to_string())
    }

    /// Redact `event_id`, optionally with a reason. Returns the redaction event's id.
    pub async fn redact(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        reason: Option<&str>,
    ) -> Result<String, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let event_id = parse_event_id(event_id)?;
        let resp = room
            .redact(&event_id, reason, None)
            .await
            .map_err(|e| map_sdk_err(matrix_sdk::Error::from(e)))?;
        Ok(resp.event_id.to_string())
    }

    /// Send an `m.reaction` annotating `event_id` with `key` (an emoji or short
    /// string). Returns the reaction event's id.
    pub async fn react(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        key: &str,
    ) -> Result<String, GatewayError> {
        self.react_with_shortcode(account_id, room_id, event_id, key, None)
            .await
    }

    /// Send an image reaction with optional plain-text display metadata.
    pub async fn react_with_shortcode(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        key: &str,
        shortcode: Option<&str>,
    ) -> Result<String, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let event_id = parse_event_id(event_id)?;
        let content = ReactionEventContent::new(Annotation::new(event_id, key.to_owned()));
        let resp = if let Some(name) = shortcode {
            let name = axon_core::image_pack::reaction_shortcode(name)
                .filter(|_| axon_core::media::parse_mxc(key).is_some())
                .ok_or_else(|| GatewayError::Invalid("invalid custom reaction name/key".into()))?;
            let mut content = serde_json::to_value(content)
                .map_err(|_| GatewayError::Invalid("invalid reaction content".into()))?;
            content["shortcode"] = serde_json::Value::String(name.to_owned());
            room.send_raw("m.reaction", content)
                .await
                .map_err(map_sdk_err)?
        } else {
            room.send(content).await.map_err(map_sdk_err)?
        };
        Ok(resp.response.event_id.to_string())
    }

    /// Mark `event_id` read: sets the public read receipt (`m.read`) and the
    /// private fully-read marker to the same event in a single
    /// `POST /rooms/{roomId}/read_markers` call, so third-party Matrix clients
    /// reading standard receipt state see the room as read (ADR 0067).
    ///
    /// The caller's event id is sent **verbatim**. Choosing it is the client's
    /// job, because only the client knows which events it displayed: a receipt is
    /// interpreted in arrival order while every read surface sorts by
    /// `origin_ts`, so the client names the greatest `EventDto::arrival_order`
    /// among the events it actually showed (ADR 0089).
    ///
    /// An earlier version of this method resolved the target here, substituting
    /// the last event of the SDK's event-cache chunk when it looked like the
    /// client must have displayed it. That was unsound: a client pages by display
    /// order, so an event stamped older than its page floor is not in the page at
    /// all, and substituting it acknowledged messages that were never shown.
    /// Visibility is not derivable server-side, so it is not inferred here.
    pub async fn send_read_receipt(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let event_id = parse_event_id(event_id)?;
        self.send_receipts(account_id, room_id, &room, event_id)
            .await
    }

    /// Mark a room read without a client having displayed it, and return the
    /// event the receipt named (ADR 0153).
    ///
    /// The user asked to clear the room whatever is in it, so there is nothing
    /// displayed to respect and the target is the room's newest event. That is
    /// the newest one in matrix-sdk's event cache, because the unread counts
    /// are computed over the same events in the same order: a receipt there
    /// leaves nothing after it to count. A room whose events matrix-sdk has not
    /// loaded falls back to the last arrival Axon stored. If the cache cannot
    /// be read the room fails instead, so its badge stays and can be retried.
    pub async fn mark_room_read(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<String, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let event_id = match newest_cached_event(&room).await? {
            Some(event_id) => event_id,
            None => {
                let stored = self
                    .store
                    .newest_arrival(account_id, room_id)
                    .await
                    .map_err(|err| {
                        GatewayError::Internal(format!("reading the newest stored event: {err}"))
                    })?
                    .ok_or_else(|| GatewayError::NoEvents(room_id.to_owned()))?;
                tracing::debug!(
                    %account_id, %room_id, event_id = %stored,
                    "marking a room read from stored events; matrix-sdk holds none"
                );
                parse_event_id(&stored)?
            }
        };
        self.send_receipts(account_id, room_id, &room, event_id.clone())
            .await?;
        Ok(event_id.to_string())
    }

    /// Send the public read receipt and the fully-read marker for `event_id`.
    async fn send_receipts(
        &self,
        account_id: Uuid,
        room_id: &str,
        room: &Room,
        event_id: OwnedEventId,
    ) -> Result<(), GatewayError> {
        let receipts = Receipts::new()
            .fully_read_marker(event_id.clone())
            .public_read_receipt(event_id);
        let outcome = room
            .send_multiple_receipts(receipts)
            .await
            .map_err(map_sdk_err);
        self.note_room_reachability(account_id, room_id, &outcome)
            .await;
        outcome
    }

    /// Record what this send just revealed about whether the homeserver still
    /// serves the room (ADR 0090).
    ///
    /// A failure only ever writes a `suspect` row — deliberately no verdict. The
    /// rejection a purged room produces (`404 M_UNKNOWN: Could not find event …`)
    /// is scoped to the *event*, so it cannot be told apart from "that one event
    /// is unknown" here, and a transient failure looks the same again. The
    /// watcher's own bounded probe decides, which also keeps this call's latency
    /// budget (`sync.read_receipt_timeout_secs`) free of an extra round trip.
    ///
    /// A success clears any row unconditionally rather than reading first: it is
    /// one indexed delete that matches nothing in the normal case, and it is how
    /// a room that comes back — a restored purge, a re-created portal — recovers
    /// without anyone intervening.
    async fn note_room_reachability(
        &self,
        account_id: Uuid,
        room_id: &str,
        outcome: &Result<(), GatewayError>,
    ) {
        let result = match outcome {
            Ok(()) => {
                self.store
                    .clear_room_upstream_reconcile(account_id, room_id)
                    .await
            }
            Err(err) => {
                self.store
                    .flag_room_upstream_suspect(account_id, room_id, &err.to_string())
                    .await
            }
        };
        if let Err(err) = result {
            // Never fatal to the send's own outcome: this is bookkeeping for a
            // background sweep, and the next attempt records it again.
            tracing::warn!(
                %account_id, %room_id, error = %err,
                "failed to record room reachability"
            );
        }
    }

    /// Set (or clear) this account's typing indicator in a room (ADR 0068,
    /// M19a). The SDK debounces/expires the underlying `m.typing` event itself;
    /// this issues one `PUT /rooms/{roomId}/typing/{userId}` per call.
    pub async fn send_typing_notice(
        &self,
        account_id: Uuid,
        room_id: &str,
        typing: bool,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        room.typing_notice(typing).await.map_err(map_sdk_err)
    }

    /// Leave this room (ADR 0068, M19b), or decline a pending invite (ADR 0091).
    /// The `m.room.member` leave event this produces already drives existing
    /// downstream handling — the ADR 0037 membership filter and ADR 0044's
    /// opt-in `purge_on_leave` — via the sync path's own `persist_state_event`;
    /// this method only issues the call, except where no sync will follow: see
    /// [`Self::record_unsynced_departure`].
    ///
    /// Sliding Sync can evict an invited room from the SDK's in-memory map
    /// while Axon still lists it in `room_invites`. Reject must not depend
    /// on `get_room`: a missing local [`Room`] falls through to the same
    /// `POST /_matrix/client/v3/rooms/{roomId}/leave` the SDK would send.
    /// A homeserver `M_FORBIDDEN` on that fallback reports
    /// [`LeaveOutcome::Unconfirmed`] rather than a plain success — see that
    /// variant for why the distinction matters.
    ///
    /// A `404` carrying `M_NOT_FOUND`/`M_UNKNOWN` is different in kind: the
    /// server is denying the room exists, which leaves no membership to
    /// confirm. That reports [`LeaveOutcome::Gone`] from *either* path — the
    /// SDK's `Room::leave` does not converge its own state on that error, so
    /// ADR 0091's exemption for it no longer applies (ADR 0094).
    ///
    /// That classification is deliberately independent of the room's state:
    /// leaving a *joined* room the server has disowned reports `Gone` too. You
    /// cannot be joined to a room the homeserver cannot resolve, so `200` is
    /// the honest answer and dropping it from the SDK's view is convergence,
    /// not loss — and the joined case is the more forgiving of the two if the
    /// `404` were somehow spurious. Axon's own `events`/`room_state`
    /// projections are untouched either way, the dead-room set is only ever
    /// consulted by the invite watcher, and sync re-delivers a joined room the
    /// server does still have. Only the invite path can act destructively on
    /// this, which is why the `(status, errcode)` pair is narrow.
    pub async fn leave(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<LeaveOutcome, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let parsed =
            RoomId::parse(room_id).map_err(|e| GatewayError::Invalid(format!("room id: {e}")))?;
        if let Some(room) = client.get_room(&parsed) {
            return match room.leave().await {
                Ok(()) => Ok(LeaveOutcome::Left),
                // `Room::leave` forgets an invited room for us — but only once
                // the homeserver call succeeds. Against a room the server has
                // disowned it logs `ignore_error=false should_forget=true` and
                // returns before forgetting anything, so the room stays
                // `Invited` in the SDK and the invite is unclearable. ADR 0091
                // exempted this path from the unconfirmed treatment on the
                // premise that the SDK converges its own state here; ADR 0094
                // withdraws that exemption for the one answer that is
                // unambiguous.
                Err(err) if denies_knowing_room(&err) => {
                    self.note_room_gone(&client, account_id, &parsed).await;
                    Ok(LeaveOutcome::Gone)
                }
                Err(err) => Err(map_sdk_err(err)),
            };
        }
        tracing::info!(
            %account_id,
            %room_id,
            "leave: no local Room handle; sending client-server leave"
        );
        match client
            .send(leave_room::v3::Request::new(parsed.to_owned()))
            .await
        {
            Ok(_) => Ok(LeaveOutcome::LeftUnsynced),
            Err(err) => {
                let sdk_err = matrix_sdk::Error::from(err);
                if denies_knowing_room(&sdk_err) {
                    self.note_room_gone(&client, account_id, &parsed).await;
                    return Ok(LeaveOutcome::Gone);
                }
                if leave_fallback_is_unconfirmed(sdk_err.client_api_error_kind()) {
                    tracing::info!(
                        %account_id,
                        %room_id,
                        error_kind = ?sdk_err.client_api_error_kind(),
                        "leave: homeserver refused without a local Room; \
                         membership unconfirmed"
                    );
                    Ok(LeaveOutcome::Unconfirmed)
                } else {
                    Err(map_sdk_err(sdk_err))
                }
            }
        }
    }

    /// Store this account's departure from a room the SDK does not know, after
    /// [`LeaveOutcome::LeftUnsynced`] (ADR 0037, amended).
    ///
    /// A new session's first sync omits rooms the account already left. If it
    /// left while Axon had no working session, `room_state` still says `join`,
    /// so the room stays listed. Leaving it again succeeds on the homeserver
    /// but changes nothing there, so no event arrives to correct the row.
    ///
    /// This stores the homeserver's own membership event rather than an
    /// invented one, and only if it is a leave or ban: another client may have
    /// rejoined since. Only `room_state` is written. The event does not go into
    /// the timeline, where it would hide that the events before it are missing.
    ///
    /// The leave has already succeeded, so the caller bounds this and logs a
    /// failure instead of reporting it. The room then stays listed, and leaving
    /// it again retries. That does not help with a room the account has
    /// forgotten: Synapse refuses this read each time (issue #143).
    pub async fn record_unsynced_departure(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<(), GatewayError> {
        let message = match self.store_departure(account_id, room_id).await? {
            DepartureRecord::Stored => {
                "leave: stored the homeserver's membership for a room sync does not report"
            }
            DepartureRecord::Unchanged => {
                "leave: the homeserver's membership is a leave, but the stored one did not change"
            }
            DepartureRecord::NotDeparted => {
                "leave: the homeserver's current membership is not a leave; kept the stored one"
            }
        };
        tracing::info!(%account_id, %room_id, "{message}");
        Ok(())
    }

    /// [`Self::record_unsynced_departure`], reporting what it did.
    async fn store_departure(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<DepartureRecord, GatewayError> {
        use matrix_sdk::ruma::api::client::state::get_state_event_for_key::v3::{
            Request, StateEventFormat,
        };

        let client = self.manager.get_or_connect(account_id).await?;
        let room_id =
            RoomId::parse(room_id).map_err(|e| GatewayError::Invalid(format!("room id: {e}")))?;
        let user_id = client
            .user_id()
            .ok_or_else(|| GatewayError::NotConnected("the client has no session".to_owned()))?;
        let mut request = Request::new(
            room_id.clone(),
            StateEventType::RoomMember,
            user_id.to_string(),
        );
        request.format = StateEventFormat::Event;
        let raw = client
            .send(request)
            .await
            .map_err(|err| map_sdk_err(err.into()))?
            .into_event();
        let invalid =
            |err: serde_json::Error| GatewayError::Upstream(format!("invalid member event: {err}"));
        // A homeserver that ignores `format` returns only the content, which
        // has no event ID and fails here.
        let event = raw
            .deserialize_as_unchecked::<AnySyncStateEvent>()
            .map_err(invalid)?;
        if event.event_type() != StateEventType::RoomMember || event.state_key() != user_id.as_str()
        {
            return Err(GatewayError::Upstream(
                "the homeserver returned a different state event".to_owned(),
            ));
        }
        let raw: Value = raw.deserialize_as_unchecked().map_err(invalid)?;

        let upsert = RoomStateUpsert {
            account_id,
            room_id: room_id.as_str(),
            event_type: "m.room.member",
            state_key: user_id.as_str(),
            event_id: event.event_id().as_str(),
            sender: event.sender().as_str(),
            origin_ts: crate::engine::saturating_i64(u64::from(event.origin_server_ts().0)),
            content: raw.get("content").cloned(),
        };
        if !upsert.is_local_departure(Some(user_id.as_str())) {
            return Ok(DepartureRecord::NotDeparted);
        }
        let changes = self
            .store
            .upsert_room_state_with_redaction_and_purge(
                &upsert,
                Some(user_id.as_str()),
                crate::engine::state_redaction_evidence(&event, &raw),
                self.manager.purge_on_leave(),
            )
            .await
            .map_err(|err| GatewayError::Internal(format!("storing the member event: {err}")))?;
        if !changes.changed {
            return Ok(DepartureRecord::Unchanged);
        }
        // What `mark_room_state_changes` marks when sync stores this account's
        // own membership. Its coalescer belongs to the account's sync run, and
        // one event needs no coalescing.
        let _ = self
            .live_tx
            .send(LiveFrame::RoomDetailsChanged(RoomDetailsFrame {
                account_id,
                room_id: room_id.to_string(),
                sources: [RoomDetailSource::Members, RoomDetailSource::SpaceGraph].into(),
            }));
        Ok(DepartureRecord::Stored)
    }

    /// Record that the homeserver disowned this room, in both places that
    /// would otherwise resurrect it (ADR 0094).
    ///
    /// The SDK offers no way to evict a room from its in-memory list, so the
    /// manager's set is what stops the invite watcher re-persisting the row
    /// for the life of this process; dropping the room from the state store is
    /// what stops it coming back on the next boot. Both are best-effort: a
    /// failure here costs a stale row, never a wrong deletion.
    async fn note_room_gone(&self, client: &Client, account_id: Uuid, room_id: &RoomId) {
        self.manager.mark_room_dead(account_id, room_id.to_owned());
        if let Err(err) = client.state_store().remove_room(room_id).await {
            tracing::warn!(
                %account_id,
                %room_id,
                error = %err,
                "homeserver disowned this room but dropping it from the SDK \
                 state store failed; it will reappear after a restart"
            );
        } else {
            tracing::info!(
                %account_id,
                %room_id,
                "homeserver denies knowing this room; dropped from the SDK state store"
            );
        }
    }

    /// Forget a left or banned-from room (ADR 0068, M19b). The homeserver only
    /// accepts this for a room in `Left`/`Banned` state; a still-joined or
    /// -invited room is rejected up front as a clean 400 rather than round-
    /// tripping to the SDK for a `WrongRoomState` error that `map_sdk_err`
    /// can't distinguish from an upstream failure.
    pub async fn forget(&self, account_id: Uuid, room_id: &str) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        match room.state() {
            RoomState::Left | RoomState::Banned => {}
            other => {
                return Err(GatewayError::Invalid(format!(
                    "cannot forget a room in state {other:?}; only left or banned rooms can be forgotten"
                )))
            }
        }
        room.forget().await.map_err(map_sdk_err)
    }

    /// Invite `user_id` to this room (ADR 0068, M19b).
    pub async fn invite(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let user_id = parse_user_id(user_id)?;
        room.invite_user_by_id(&user_id).await.map_err(map_sdk_err)
    }

    /// Kick `user_id` from this room, optionally with a reason (ADR 0068, M19b).
    pub async fn kick(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let user_id = parse_user_id(user_id)?;
        room.kick_user(&user_id, reason).await.map_err(map_sdk_err)
    }

    /// Ban `user_id` from this room, optionally with a reason (ADR 0068, M19b).
    pub async fn ban(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let user_id = parse_user_id(user_id)?;
        room.ban_user(&user_id, reason).await.map_err(map_sdk_err)
    }

    /// Unban `user_id` from this room, optionally with a reason (ADR 0068, M19b).
    pub async fn unban(
        &self,
        account_id: Uuid,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let user_id = parse_user_id(user_id)?;
        room.unban_user(&user_id, reason).await.map_err(map_sdk_err)
    }

    /// Join a room by id or alias (ADR 0068, M19c). No `Room` handle exists
    /// yet, so this resolves via `ClientManager::get_or_connect` directly
    /// rather than `Self::room()`. `server_names` supplies federation-
    /// resolution hints for an alias this account's client has no direct path
    /// to. Returns the joined room's id.
    pub async fn join(
        &self,
        account_id: Uuid,
        room_id_or_alias: &str,
        server_names: &[String],
    ) -> Result<String, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let id = parse_room_id_or_alias(room_id_or_alias)?;
        let server_names = parse_server_names(server_names)?;
        let room = match client.join_room_by_id_or_alias(&id, &server_names).await {
            Ok(room) => room,
            Err(err) => {
                // Accepting an invite to a room the homeserver has disowned is
                // the same positive evidence a reject gets, so record it here
                // too — otherwise the failed accept leaves the row in place and
                // the user has no way to clear it (ADR 0094). Only for a room
                // *id*: an alias that won't resolve says nothing about any room
                // `room_invites` tracks.
                if denies_knowing_room(&err) {
                    if let Ok(room_id) = RoomId::parse(id.as_str()) {
                        self.note_room_gone(&client, account_id, &room_id).await;
                    }
                }
                return Err(map_sdk_err(err));
            }
        };
        Ok(room.room_id().to_string())
    }

    /// Knock on a room, optionally with a reason (ADR 0068, M19c). Returns
    /// the id of the room knocked on.
    pub async fn knock(
        &self,
        account_id: Uuid,
        room_id_or_alias: &str,
        reason: Option<&str>,
        server_names: &[String],
    ) -> Result<String, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let id = parse_room_id_or_alias(room_id_or_alias)?;
        let server_names = parse_server_names(server_names)?;
        let room = client
            .knock(id, reason.map(ToOwned::to_owned), server_names)
            .await
            .map_err(map_sdk_err)?;
        Ok(room.room_id().to_string())
    }

    /// Create a new room (ADR 0068, M19c). See [`build_create_room_request`]
    /// for the `encrypted` → `initial_state` translation. Returns the created
    /// room's id.
    ///
    /// **Not idempotent.** Matrix's `createRoom` endpoint has no idempotency
    /// key, so a caller that retries this call after an
    /// `axon.sync.room_entry_timeout_secs` timeout — believing the first
    /// attempt failed, when it may have actually succeeded upstream after
    /// Axon's client-side future was dropped — will create a second, distinct
    /// room. This is an accepted, documented risk rather than a solved one;
    /// there is no Matrix-spec-level fix available at this layer.
    pub async fn create_room(
        &self,
        account_id: Uuid,
        request: CreateRoomRequest,
    ) -> Result<String, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let built = build_create_room_request(request)?;
        let is_direct = built.is_direct;
        let invite = built.invite.clone();
        let lock = self.direct_lock(account_id);
        let _direct = if is_direct {
            Some(lock.lock().await)
        } else {
            None
        };
        let room = client.create_room(built).await.map_err(map_sdk_err)?;
        // `Client::create_room` already attempts `mark_as_dm` internally when
        // `is_direct` and `invite` are both set, but it only logs a failure
        // there rather than surfacing it — so double-check the outcome and
        // retry explicitly (propagating any error through our own structured
        // logging) if it didn't actually land.
        if is_direct && !invite.is_empty() && !room.is_direct().await.unwrap_or(false) {
            client
                .account()
                .mark_as_dm(room.room_id(), &invite)
                .await
                .map_err(map_sdk_err)?;
        }
        Ok(room.room_id().to_string())
    }

    /// Create a DM with `user_id` (ADR 0068, M19c). Delegates to
    /// the SDK's `Client::create_dm`, which — with the `e2e-encryption`
    /// feature this crate already enables — bundles `m.room.encryption` into
    /// `initial_state` and attempts `mark_as_dm` internally. That internal
    /// attempt only logs a failure rather than surfacing it, so this method
    /// double-checks the outcome and retries explicitly (propagating any
    /// error through our own structured logging) if it didn't land. Returns
    /// the DM room's id.
    ///
    /// Shares `create_room`'s non-idempotency risk: a client retry after an
    /// Axon-side timeout can create a second DM room upstream.
    pub async fn create_dm(&self, account_id: Uuid, user_id: &str) -> Result<String, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let user_id = parse_user_id(user_id)?;
        let lock = self.direct_lock(account_id);
        let _direct = lock.lock().await;
        let room = client.create_dm(&user_id).await.map_err(map_sdk_err)?;
        if !room.is_direct().await.unwrap_or(false) {
            client
                .account()
                .mark_as_dm(room.room_id(), std::slice::from_ref(&user_id))
                .await
                .map_err(map_sdk_err)?;
        }
        Ok(room.room_id().to_string())
    }

    /// Set this room's `m.room.name` (ADR 0068, M19d). An empty `name` clears
    /// it — the SDK has no separate "remove" primitive for name/topic (unlike
    /// avatar), so a blank value is the clear signal.
    pub async fn set_name(
        &self,
        account_id: Uuid,
        room_id: &str,
        name: &str,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        ensure_joined(&room)?;
        room.set_name(name.to_owned()).await.map_err(map_sdk_err)?;
        Ok(())
    }

    /// Set this room's `m.room.topic` (ADR 0068, M19d). An empty `topic`
    /// clears it, same convention as [`set_name`](Self::set_name).
    pub async fn set_topic(
        &self,
        account_id: Uuid,
        room_id: &str,
        topic: &str,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        ensure_joined(&room)?;
        room.set_room_topic(topic).await.map_err(map_sdk_err)?;
        Ok(())
    }

    /// Upload `attachment`'s bytes as this room's avatar and set
    /// `m.room.avatar` to the resulting `mxc://` URI in one call
    /// (`Room::upload_avatar`, ADR 0068 M19d) — mirroring `send_media`'s
    /// single-call upload+send shape. The avatar must be an image regardless
    /// of the staged upload's own `kind` metadata, so this always validates
    /// against [`MediaSendKind::Image`] rather than trusting the caller's
    /// staged `kind` — and, unlike `send_media`, a missing `content_type` is
    /// rejected rather than defaulted to `image/png`: `effective_mime`'s
    /// "assume PNG when absent" fallback exists for message sends where any
    /// declared kind is acceptable, but here it would silently accept
    /// non-image bytes with no real validation at all.
    ///
    /// See [`ensure_joined`] for why the room-state precondition is checked
    /// explicitly here rather than left to the SDK.
    pub async fn set_avatar(
        &self,
        account_id: Uuid,
        room_id: &str,
        attachment: MediaAttachment,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        ensure_joined(&room)?;
        let content_type = attachment.content_type.as_deref().ok_or_else(|| {
            GatewayError::Invalid("avatar upload must declare a content type".to_owned())
        })?;
        let content_type = effective_mime(MediaSendKind::Image, Some(content_type))?;
        // matrix-sdk 0.21.0's `Room::upload_avatar`, in its two steps, so the
        // upload's refusal as too large is told apart from the state event's:
        // the same `Media::upload` (default request config, no thumbnail),
        // then `set_avatar_url` with an `ImageInfo` carrying only the
        // blurhash and mimetype, as the helper builds from the `None` Axon
        // always passed. Recheck against the helper on an SDK upgrade.
        let upload = room
            .client()
            .media()
            .upload(&content_type, avatar_bytes(attachment)?, None)
            .await
            .map_err(|err| map_upload_err(err, &self.upload_refusals(account_id, &room)))?;
        let mut info = matrix_sdk::ruma::events::room::avatar::ImageInfo::new();
        info.blurhash = upload.blurhash;
        info.mimetype = Some(content_type.to_string());
        room.set_avatar_url(&upload.content_uri, Some(info))
            .await
            .map_err(map_sdk_err)?;
        Ok(())
    }

    /// Clear this room's `m.room.avatar` (ADR 0068, M19d). See
    /// [`ensure_joined`] for why the room-state precondition is checked
    /// explicitly here rather than left to the SDK.
    pub async fn remove_avatar(&self, account_id: Uuid, room_id: &str) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        ensure_joined(&room)?;
        room.remove_avatar().await.map_err(map_sdk_err)?;
        Ok(())
    }

    /// Add or update `tag` on this room, with an optional sort `order`
    /// (ADR 0068, M19d). Unlike `name`/`topic`/`avatar`, this writes **room
    /// account data** (`m.tag`, private to this account), not a state event —
    /// there is no `Room::state()`/`send_state_event` involved, only
    /// `Room::set_tag`'s direct `create_tag` call, which the homeserver
    /// accepts regardless of local join state, so this doesn't need
    /// [`ensure_joined`].
    pub async fn set_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
        order: Option<f64>,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let tag_name = parse_tag_name(tag)?;
        let order = validate_tag_order(order)?;
        let mut tag_info = TagInfo::new();
        tag_info.order = order;
        room.set_tag(tag_name, tag_info)
            .await
            .map_err(map_sdk_err)?;
        persist_local_m_tag(
            &self.store,
            &self.live_tx,
            account_id,
            room_id,
            TagWrite::Set { tag, order },
        )
        .await;
        Ok(())
    }

    /// Remove `tag` from this room (ADR 0068, M19d). Same account-data
    /// caveat as [`set_tag`](Self::set_tag).
    pub async fn remove_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        let tag_name = parse_tag_name(tag)?;
        room.remove_tag(tag_name).await.map_err(map_sdk_err)?;
        persist_local_m_tag(
            &self.store,
            &self.live_tx,
            account_id,
            room_id,
            TagWrite::Remove { tag },
        )
        .await;
        Ok(())
    }

    /// Mark this room as a direct message, or not, in the account's
    /// `m.direct` map (ADR 0103). Like a tag this is account data, private to
    /// the account. Marking needs a joined room, whose other members are who
    /// the room is with; unmarking works for any room the client knows.
    ///
    /// The local copy is updated at once so `GET /v1/rooms` need not wait for
    /// the sync echo, and under the lock, so copies land in the order of the
    /// homeserver writes.
    pub async fn set_direct(
        &self,
        account_id: Uuid,
        room_id: &str,
        direct: bool,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        if direct && room.state() != RoomState::Joined {
            return Err(GatewayError::Invalid(format!(
                "only a joined room can be marked as a direct message; this room is {:?}",
                room.state()
            )));
        }
        let lock = self.direct_lock(account_id);
        let _direct = lock.lock().await;
        let content = crate::direct_rooms::set(&room, direct).await?;
        persist_local_account_data(&self.store, &self.live_tx, account_id, "m.direct", content)
            .await;
        Ok(())
    }

    /// This room's notification setting and the mode in force (ADR 0145
    /// § 1), read from the client's shared push-rule view.
    pub async fn room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomNotificationState, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        crate::notification_settings::ensure_joined(&room)?;
        let settings = room.notifications().get(&room.client()).await;
        crate::notification_settings::room_state(&settings, &room).await
    }

    /// Give this room `setting` (ADR 0145 § 1) through matrix-sdk's
    /// `NotificationSettings`, under the view's write lock, and read the
    /// result back from the same view, which has already applied the write.
    /// [`GatewayError::PushRulesChanged`] when sync kept replacing the rules
    /// under the write.
    pub async fn set_room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
        setting: RoomNotificationSetting,
    ) -> Result<RoomNotificationState, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        crate::notification_settings::ensure_joined(&room)?;
        crate::notification_settings::set_room(room.notifications(), &room, setting).await
    }

    /// This account's notification settings (ADR 0145 § 1).
    pub async fn notification_settings(
        &self,
        account_id: Uuid,
    ) -> Result<AccountNotificationSettings, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        Ok(crate::notification_settings::account_settings(client.notifications(), &client).await)
    }

    /// Apply `change` to this account's notification settings (ADR 0145
    /// § 1) and read them back.
    pub async fn set_notification_settings(
        &self,
        account_id: Uuid,
        change: AccountNotificationSettingsChange,
    ) -> Result<AccountNotificationSettings, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        crate::notification_settings::set_account(client.notifications(), &client, change).await
    }

    /// Set this room's power levels — role thresholds (`ban`/`invite`/`kick`/
    /// `redact`/`events_default`/`state_default`/`users_default`) and
    /// individual per-user levels, merged into one `m.room.power_levels`
    /// state event (ADR 0068, M19e). See [`merge_power_level_changes`] for
    /// why this doesn't call matrix-sdk's own
    /// `apply_power_level_changes`/`update_power_levels` helpers directly.
    ///
    /// Before sending, [`check_self_demotion_guardrail`] verifies this
    /// request doesn't itself drop the caller's own resolved power level
    /// below what's needed to send another `m.room.power_levels` event. See
    /// [`ensure_joined`] for why the room-state precondition is checked
    /// explicitly here rather than left to the SDK.
    ///
    /// The whole read-merge-check-send sequence runs under a per-`(account_id,
    /// room_id)` lock (see [`PowerLevelLocks`]): without it, two concurrent
    /// calls for the same room could each read the same pre-change snapshot,
    /// pass the guardrail against their own now-stale copy, and have the
    /// second `send_state_event` silently clobber the first's changes —
    /// exactly the kind of shared-mutable-state race the guardrail exists to
    /// close, just from a second writer instead of this request's own two
    /// change axes (which [`merge_power_level_changes`]'s single-send design
    /// already closes).
    pub async fn set_power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
        changes: PowerLevelChanges,
    ) -> Result<(), GatewayError> {
        let room = self.room(account_id, room_id).await?;
        ensure_joined(&room)?;

        let lock = self.power_level_lock(account_id, room_id);
        let _guard = lock.lock().await;

        let before = room
            .power_levels()
            .await
            .map_err(|e| map_sdk_err(e.into()))?;
        let mut merged = before.clone();
        merge_power_level_changes(&mut merged, &changes)?;
        check_self_demotion_guardrail(
            &before,
            &merged,
            room.own_user_id(),
            changes.acknowledge_self_demotion,
        )?;

        let content = RoomPowerLevelsEventContent::try_from(merged)
            .map_err(|e| GatewayError::Invalid(format!("power levels: {e}")))?;
        room.send_state_event(content).await.map_err(map_sdk_err)?;
        Ok(())
    }

    /// Read this room's fully resolved power levels, defaults filled in
    /// (ADR 0068, M19e) — the same computation
    /// [`set_power_levels`](Self::set_power_levels) performs internally for its
    /// guardrail, exposed as its own read so a client can build a power-levels UI. No
    /// generic Tier-2 state read exists yet to cover this (ADR 0055's
    /// proposal was never implemented), so without this there would be no
    /// way for a client to read a room's power levels through Axon at all.
    /// Shares [`set_power_levels`](Self::set_power_levels)'s [`ensure_joined`]
    /// guard so a left/banned/invited room's stale cached state can't be read
    /// through this route either, even though matrix-sdk's own `get_room`/
    /// `power_levels()` would otherwise happily return it.
    pub async fn power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<ResolvedPowerLevels, GatewayError> {
        let room = self.room(account_id, room_id).await?;
        Self::read_power_levels(&room, account_id, room_id).await
    }

    /// A cold or busy account cannot supply roles. Never initiate a connection
    /// from the member list or wait on the account lifecycle lock.
    pub async fn cached_power_levels(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Option<ResolvedPowerLevels> {
        let room = self
            .manager
            .cached(account_id)?
            .room(&RoomId::parse(room_id).ok()?)?;
        Self::read_power_levels(&room, account_id, room_id)
            .await
            .ok()
    }

    async fn read_power_levels(
        room: &Room,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<ResolvedPowerLevels, GatewayError> {
        ensure_joined(room)?;
        let power_levels = room
            .power_levels()
            .await
            .map_err(|e| map_sdk_err(e.into()))?;
        Ok(resolve_power_levels(
            power_levels,
            room.own_user_id(),
            account_id,
            room_id,
        ))
    }

    /// Set this account's own display name (ADR 0068, M19f). An empty
    /// `display_name` clears it — the same "blank clears" convention as
    /// [`set_name`](Self::set_name) — issuing the SDK's real
    /// profile-field-delete call (`Account::set_display_name(None)`) rather
    /// than writing an empty string to the homeserver.
    pub async fn set_display_name(
        &self,
        account_id: Uuid,
        display_name: &str,
    ) -> Result<(), GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let name = (!display_name.is_empty()).then_some(display_name);
        client
            .account()
            .set_display_name(name)
            .await
            .map_err(map_sdk_err)
    }

    /// Upload `attachment`'s bytes as this account's avatar and set the
    /// account's profile avatar to the resulting `mxc://` URI in one call
    /// (`Account::upload_avatar`, ADR 0068 M19f) — mirroring
    /// [`set_avatar`](Self::set_avatar)'s (room avatar) single-call
    /// upload+set shape and its same validation: the avatar must be an
    /// image regardless of the staged upload's own `kind` metadata, and a
    /// missing `content_type` is rejected rather than defaulted.
    pub async fn set_account_avatar(
        &self,
        account_id: Uuid,
        attachment: MediaAttachment,
    ) -> Result<(), GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let content_type = attachment.content_type.as_deref().ok_or_else(|| {
            GatewayError::Invalid("avatar upload must declare a content type".to_owned())
        })?;
        let content_type = effective_mime(MediaSendKind::Image, Some(content_type))?;
        // matrix-sdk 0.21.0's `Account::upload_avatar`, in its two steps, as
        // for a room avatar: `Media::upload`, then `set_avatar_url`.
        let upload = client
            .media()
            .upload(&content_type, avatar_bytes(attachment)?, None)
            .await
            .map_err(|err| map_upload_err(err, &self.upload_refusals(account_id, &client)))?;
        client
            .account()
            .set_avatar_url(Some(&upload.content_uri))
            .await
            .map_err(map_sdk_err)?;
        Ok(())
    }

    /// Clear this account's profile avatar (ADR 0068, M19f).
    pub async fn remove_account_avatar(&self, account_id: Uuid) -> Result<(), GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        client
            .account()
            .set_avatar_url(None)
            .await
            .map_err(map_sdk_err)
    }

    /// Read `user_id`'s Matrix profile (ADR 0068, M19f). `user_id` may be
    /// this account's own user id or any other user's; either returned field
    /// may be absent for a user who never set it, not an error.
    pub async fn fetch_user_profile_of(
        &self,
        account_id: Uuid,
        user_id: &str,
    ) -> Result<MatrixProfile, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let user_id = parse_user_id(user_id)?;
        let response = client
            .account()
            .fetch_user_profile_of(&user_id)
            .await
            .map_err(map_sdk_err)?;
        let display_name = response
            .get_static::<DisplayName>()
            .map_err(|e| GatewayError::Upstream(format!("profile display_name: {e}")))?;
        let avatar_url = response
            .get_static::<AvatarUrl>()
            .map_err(|e| GatewayError::Upstream(format!("profile avatar_url: {e}")))?
            .map(|url| url.to_string());
        Ok(MatrixProfile {
            display_name,
            avatar_url,
        })
    }

    /// Add `user_id` to this account's ignore list (ADR 0068, M19f). Rejects
    /// an attempt to ignore this account's own user id up front as a clean
    /// `400` — the SDK's own guard (`Error::CantIgnoreLoggedInUser`) is a
    /// local precondition failure, not a homeserver response, so it carries
    /// no `client_api_error_kind` and `map_sdk_err`'s catch-all would
    /// otherwise surface it as a misleading `502`.
    pub async fn ignore_user(&self, account_id: Uuid, user_id: &str) -> Result<(), GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let user_id = parse_user_id(user_id)?;
        if Some(user_id.as_ref()) == client.user_id() {
            return Err(GatewayError::Invalid(
                "cannot ignore this account's own user id".to_owned(),
            ));
        }
        client
            .account()
            .ignore_user(&user_id)
            .await
            .map_err(map_sdk_err)
    }

    /// Remove `user_id` from this account's ignore list (ADR 0068, M19f).
    pub async fn unignore_user(&self, account_id: Uuid, user_id: &str) -> Result<(), GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let user_id = parse_user_id(user_id)?;
        client
            .account()
            .unignore_user(&user_id)
            .await
            .map_err(map_sdk_err)
    }

    /// Search a homeserver's public-room directory (`public_rooms_filtered`,
    /// ADR 0068 M19f). Unlike every other M19f method, this is a paginated
    /// **read**: `query.server`, when set, searches that server's directory
    /// instead of the account's own homeserver's.
    pub async fn public_rooms(
        &self,
        account_id: Uuid,
        query: PublicRoomsQuery,
    ) -> Result<PublicRoomsPage, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let server = query.server.as_deref().map(parse_server_name).transpose()?;

        let mut request = get_public_rooms_filtered::v3::Request::new();
        request.server = server;
        request.limit = query.limit.map(UInt::from);
        request.since = query.since;
        let mut filter = Filter::new();
        filter.generic_search_term = query.search_term;
        request.filter = filter;

        let response = client
            .public_rooms_filtered(request)
            .await
            .map_err(|e| map_sdk_err(matrix_sdk::Error::from(e)))?;

        Ok(PublicRoomsPage {
            chunk: response
                .chunk
                .into_iter()
                .map(|chunk| PublicRoomSummary {
                    room_id: chunk.room_id.to_string(),
                    canonical_alias: chunk.canonical_alias.map(|a| a.to_string()),
                    name: chunk.name,
                    topic: chunk.topic,
                    avatar_url: chunk.avatar_url.map(|u| u.to_string()),
                    num_joined_members: chunk.num_joined_members.into(),
                    world_readable: chunk.world_readable,
                    guest_can_join: chunk.guest_can_join,
                    join_rule: chunk.join_rule.as_str().to_owned(),
                    room_type: chunk.room_type.map(|t| t.as_str().to_owned()),
                })
                .collect(),
            next_batch: response.next_batch,
            prev_batch: response.prev_batch,
            total_room_count_estimate: response.total_room_count_estimate.map(u64::from),
        })
    }
}

mod image_packs;

#[cfg(test)]
mod image_pack_tests;

#[cfg(test)]
mod trust_refusal_tests;

#[cfg(test)]
mod tests {
    use axon_core::{
        CreateRoomRequest, Formatted, MediaSendKind, PowerLevelChanges, Relation,
        ResolvedUserLevel, RoomPreset,
    };
    use matrix_sdk::attachment::{AttachmentInfo, BaseFileInfo, BaseImageInfo};
    use matrix_sdk::room::reply::EnforceThread;
    use matrix_sdk::ruma::api::client::room::Visibility;
    use matrix_sdk::ruma::api::error::{
        Error as MatrixApiError, ErrorBody, ErrorKind, FromHttpResponseError, StandardErrorBody,
    };
    use matrix_sdk::ruma::events::room::message::{
        AddMentions, MessageType, ReplyWithinThread, RoomMessageEventContent,
        TextMessageEventContent,
    };
    use matrix_sdk::ruma::events::room::power_levels::{
        RoomPowerLevels, RoomPowerLevelsEventContent, RoomPowerLevelsSource,
    };
    use matrix_sdk::ruma::events::room::MediaSource;
    use matrix_sdk::ruma::events::tag::TagName;
    use matrix_sdk::ruma::events::AnySyncTimelineEvent;
    use matrix_sdk::ruma::exports::http::StatusCode as HttpStatus;
    use matrix_sdk::ruma::serde::Raw;
    use matrix_sdk::ruma::{Int, OwnedMxcUri, RoomVersionId, UserId};
    use matrix_sdk::{HttpError, RumaApiError};
    use serde_json::json;

    use super::{
        attachment_info, attachment_reply, build_create_room_request,
        check_self_demotion_guardrail, denies_knowing_room, editable_message_content,
        effective_mime, is_room_gone_answer, leave_fallback_is_unconfirmed, media_message_type,
        merge_power_level_changes, message_relates_to, parse_room_id_or_alias, parse_server_name,
        parse_server_names, parse_tag_name, parse_user_id, persist_local_m_tag,
        replacement_content, resolve_power_levels, sticker_content, thread_member_root,
        validate_tag_order, TagWrite, MAX_TAG_NAME_BYTES,
    };
    use crate::error::GatewayError;

    /// A room-version-11 [`RoomPowerLevels`] with no explicit event content
    /// (spec defaults: `state_default`/`ban`/`kick`/`redact` = 50,
    /// `events_default`/`invite`/`users_default` = 0, no `users` entries),
    /// for the [`merge_power_level_changes`]/[`check_self_demotion_guardrail`]
    /// unit tests below — these are pure functions over [`RoomPowerLevels`],
    /// so no live `Room`/homeserver is needed to exercise them.
    fn default_power_levels() -> RoomPowerLevels {
        let rules = RoomVersionId::V11
            .rules()
            .expect("V11 has rules")
            .authorization;
        RoomPowerLevels::new(RoomPowerLevelsSource::None, &rules, std::iter::empty())
    }

    const REPLY_EVENT: &str = "$reply:example.org";
    const THREAD_ROOT: &str = "$thread:example.org";

    #[test]
    fn parse_user_id_accepts_a_valid_id() {
        let user_id = parse_user_id("@alice:example.org").expect("valid user id");
        assert_eq!(user_id.as_str(), "@alice:example.org");
    }

    #[test]
    fn parse_user_id_rejects_a_malformed_id() {
        let err = parse_user_id("not-a-user-id").expect_err("malformed user id should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("user id:")));
    }

    #[test]
    fn parse_room_id_or_alias_accepts_a_room_id() {
        let id = parse_room_id_or_alias("!room:example.org").expect("valid room id");
        assert_eq!(id.as_str(), "!room:example.org");
    }

    #[test]
    fn parse_room_id_or_alias_accepts_an_alias() {
        let id = parse_room_id_or_alias("#room:example.org").expect("valid room alias");
        assert_eq!(id.as_str(), "#room:example.org");
    }

    #[test]
    fn parse_room_id_or_alias_rejects_a_malformed_id() {
        let err = parse_room_id_or_alias("not-a-room-id").expect_err("malformed id should fail");
        assert!(
            matches!(err, GatewayError::Invalid(message) if message.starts_with("room id or alias:"))
        );
    }

    #[test]
    fn parse_server_name_accepts_a_valid_name() {
        let name = parse_server_name("example.org").expect("valid server name");
        assert_eq!(name.as_str(), "example.org");
    }

    #[test]
    fn parse_server_name_rejects_a_malformed_name() {
        let err = parse_server_name("not a server name").expect_err("malformed name should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("server:")));
    }

    #[test]
    fn parse_server_names_accepts_a_valid_list() {
        let names = parse_server_names(&["example.org".to_owned(), "matrix.org".to_owned()])
            .expect("valid server names");
        assert_eq!(names.len(), 2);
        assert_eq!(names[0].as_str(), "example.org");
    }

    #[test]
    fn parse_server_names_rejects_one_bad_entry() {
        let err = parse_server_names(&["example.org".to_owned(), "not a server name".to_owned()])
            .expect_err("a malformed entry should fail the whole list");
        assert!(
            matches!(err, GatewayError::Invalid(message) if message.starts_with("server name"))
        );
    }

    #[test]
    fn parse_tag_name_accepts_well_known_names() {
        assert_eq!(parse_tag_name("m.favourite").unwrap(), TagName::Favorite);
        assert_eq!(
            parse_tag_name("m.lowpriority").unwrap(),
            TagName::LowPriority
        );
        assert_eq!(
            parse_tag_name("m.server_notice").unwrap(),
            TagName::ServerNotice
        );
    }

    #[test]
    fn parse_tag_name_accepts_a_custom_user_tag() {
        let tag = parse_tag_name("u.work").expect("valid custom tag");
        assert_eq!(tag.as_ref(), "u.work");
    }

    #[test]
    fn parse_tag_name_rejects_a_bare_u_prefix() {
        let err = parse_tag_name("u.").expect_err("empty custom tag name should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("tag:")));
    }

    #[test]
    fn parse_tag_name_rejects_an_unrecognized_string() {
        let err = parse_tag_name("not-a-tag").expect_err("unrecognized tag should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("tag:")));
    }

    #[test]
    fn parse_tag_name_accepts_a_tag_at_the_byte_limit() {
        let tag = format!("u.{}", "a".repeat(MAX_TAG_NAME_BYTES - 2));
        assert_eq!(tag.len(), MAX_TAG_NAME_BYTES);
        parse_tag_name(&tag).expect("tag at the byte limit should be accepted");
    }

    #[test]
    fn leave_fallback_treats_forbidden_not_found_and_unknown_as_unconfirmed() {
        assert!(leave_fallback_is_unconfirmed(Some(&ErrorKind::Forbidden)));
        assert!(leave_fallback_is_unconfirmed(Some(&ErrorKind::NotFound)));
        assert!(leave_fallback_is_unconfirmed(Some(&ErrorKind::Unknown)));
    }

    #[test]
    fn a_404_not_found_or_unknown_is_the_room_gone_answer() {
        // Synapse's two answers for a room it cannot resolve: "Not a known
        // room" on leave, "Can't join remote room because no servers that are
        // in the room have been provided." on join. Both are 404 M_UNKNOWN.
        assert!(is_room_gone_answer(404, Some(&ErrorKind::Unknown)));
        assert!(is_room_gone_answer(404, Some(&ErrorKind::NotFound)));
    }

    #[test]
    fn forbidden_is_never_the_room_gone_answer() {
        // ADR 0091: a server ACL and "not in that room" are indistinguishable
        // without a local Room, so M_FORBIDDEN must never delete an invite —
        // it stays unconfirmed instead.
        assert!(!is_room_gone_answer(404, Some(&ErrorKind::Forbidden)));
        assert!(!is_room_gone_answer(403, Some(&ErrorKind::Forbidden)));
        assert!(leave_fallback_is_unconfirmed(Some(&ErrorKind::Forbidden)));
    }

    #[test]
    fn the_room_gone_answer_needs_the_status_not_just_the_errcode() {
        // M_UNKNOWN is Matrix's catch-all; off a 404 it says nothing about
        // whether the room exists, so it must not delete a pending invite.
        assert!(!is_room_gone_answer(500, Some(&ErrorKind::Unknown)));
        assert!(!is_room_gone_answer(400, Some(&ErrorKind::Unknown)));
        assert!(!is_room_gone_answer(404, None));
        assert!(!is_room_gone_answer(404, Some(&ErrorKind::BadState)));
    }

    #[test]
    fn leave_fallback_does_not_treat_other_kinds_as_unconfirmed() {
        assert!(!leave_fallback_is_unconfirmed(None));
        assert!(!leave_fallback_is_unconfirmed(Some(&ErrorKind::BadState)));
        assert!(!leave_fallback_is_unconfirmed(Some(
            &ErrorKind::CannotLeaveServerNoticeRoom
        )));
    }

    #[test]
    fn parse_tag_name_rejects_a_tag_over_the_byte_limit() {
        let tag = format!("u.{}", "a".repeat(MAX_TAG_NAME_BYTES - 1));
        assert_eq!(tag.len(), MAX_TAG_NAME_BYTES + 1);
        let err = parse_tag_name(&tag).expect_err("oversized tag should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("tag:")));
    }

    #[test]
    fn validate_tag_order_accepts_the_documented_range() {
        assert_eq!(validate_tag_order(None).unwrap(), None);
        assert_eq!(validate_tag_order(Some(0.0)).unwrap(), Some(0.0));
        assert_eq!(validate_tag_order(Some(1.0)).unwrap(), Some(1.0));
        assert_eq!(validate_tag_order(Some(0.5)).unwrap(), Some(0.5));
    }

    #[test]
    fn validate_tag_order_rejects_out_of_range_values() {
        for value in [-0.001, 1.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = validate_tag_order(Some(value)).expect_err("out-of-range order should fail");
            assert!(
                matches!(err, GatewayError::Invalid(message) if message.starts_with("tag order"))
            );
        }
    }

    /// After a successful homeserver write, the local `m.tag` row is upserted
    /// and an `account_data.changed` frame is published so `GET /v1/rooms` and
    /// live clients agree without waiting for the sync echo (ADR 0103).
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn persist_local_m_tag_upserts_and_publishes() {
        use axon_core::LiveFrame;
        use axon_store::Store;
        use tokio::sync::broadcast;

        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        let account = store
            .upsert_account(
                &format!("@tag-write-{}:localhost", uuid::Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account");
        let account_id = account.account_id;
        let room_id = format!("!fav-{}:localhost", uuid::Uuid::new_v4());
        let (live_tx, mut live_rx) = broadcast::channel(16);

        persist_local_m_tag(
            &store,
            &live_tx,
            account_id,
            &room_id,
            TagWrite::Set {
                tag: "m.favourite",
                order: Some(0.25),
            },
        )
        .await;

        let stored = store
            .account_data(account_id, Some(&room_id), "m.tag")
            .await
            .expect("read")
            .expect("m.tag row");
        assert_eq!(stored.content["tags"]["m.favourite"]["order"], 0.25);

        let frame = live_rx.try_recv().expect("account_data.changed frame");
        match frame {
            LiveFrame::AccountDataChanged(frame) => {
                assert_eq!(frame.account_id, account_id);
                assert_eq!(frame.room_id.as_deref(), Some(room_id.as_str()));
                assert_eq!(frame.event_type, "m.tag");
                assert_eq!(frame.content["tags"]["m.favourite"]["order"], 0.25);
            }
            other => panic!("expected AccountDataChanged, got {other:?}"),
        }

        persist_local_m_tag(
            &store,
            &live_tx,
            account_id,
            &room_id,
            TagWrite::Remove { tag: "m.favourite" },
        )
        .await;
        let stored = store
            .account_data(account_id, Some(&room_id), "m.tag")
            .await
            .expect("read")
            .expect("m.tag row");
        assert!(stored.content["tags"].get("m.favourite").is_none());
        let _ = live_rx
            .try_recv()
            .expect("remove still publishes when a row existed");

        let never = format!("!never-{}:localhost", uuid::Uuid::new_v4());
        persist_local_m_tag(
            &store,
            &live_tx,
            account_id,
            &never,
            TagWrite::Remove { tag: "m.favourite" },
        )
        .await;
        assert!(
            live_rx.try_recv().is_err(),
            "removing a tag from a room with no m.tag row must not publish"
        );
        assert!(store
            .account_data(account_id, Some(&never), "m.tag")
            .await
            .expect("read")
            .is_none());

        let _ = sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
            .bind(account_id)
            .execute(store.pool())
            .await;
    }

    #[test]
    fn build_create_room_request_maps_fields() {
        let request = CreateRoomRequest {
            name: Some("Room".to_owned()),
            topic: Some("Topic".to_owned()),
            invite: vec!["@alice:example.org".to_owned()],
            is_direct: true,
            public: true,
            preset: Some(RoomPreset::TrustedPrivate),
            encrypted: false,
        };
        let built = build_create_room_request(request).expect("valid request");
        assert_eq!(built.name.as_deref(), Some("Room"));
        assert_eq!(built.topic.as_deref(), Some("Topic"));
        assert_eq!(built.invite.len(), 1);
        assert!(built.is_direct);
        assert_eq!(built.visibility, Visibility::Public);
        assert_eq!(
            built.preset,
            Some(matrix_sdk::ruma::api::client::room::create_room::v3::RoomPreset::TrustedPrivateChat)
        );
    }

    #[test]
    fn build_create_room_request_encrypted_true_adds_encryption_initial_state() {
        let request = CreateRoomRequest {
            encrypted: true,
            ..Default::default()
        };
        let built = build_create_room_request(request).expect("valid request");
        assert_eq!(built.initial_state.len(), 1);
        let event_type: Option<String> = built.initial_state[0]
            .get_field("type")
            .expect("event has a type field");
        assert_eq!(event_type.as_deref(), Some("m.room.encryption"));
    }

    #[test]
    fn build_create_room_request_encrypted_false_has_empty_initial_state() {
        let request = CreateRoomRequest {
            encrypted: false,
            ..Default::default()
        };
        let built = build_create_room_request(request).expect("valid request");
        assert!(built.initial_state.is_empty());
    }

    #[test]
    fn build_create_room_request_rejects_bad_invite_user_id() {
        let request = CreateRoomRequest {
            invite: vec!["not-a-user-id".to_owned()],
            ..Default::default()
        };
        let err = build_create_room_request(request).expect_err("bad invite id should fail");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("user id:")));
    }

    #[test]
    fn effective_mime_uses_kind_defaults() {
        assert_eq!(
            effective_mime(MediaSendKind::Image, None).expect("image default"),
            mime::IMAGE_PNG
        );
        assert_eq!(
            effective_mime(MediaSendKind::File, None).expect("file default"),
            mime::APPLICATION_OCTET_STREAM
        );
    }

    #[test]
    fn effective_mime_accepts_matching_image_type() {
        assert_eq!(
            effective_mime(MediaSendKind::Image, Some("image/jpeg")).expect("image jpeg"),
            mime::IMAGE_JPEG
        );
    }

    #[test]
    fn effective_mime_rejects_non_image_type_for_image_send() {
        let err = effective_mime(MediaSendKind::Image, Some("application/pdf"))
            .expect_err("non-image content type should fail");

        assert!(
            matches!(err, GatewayError::Invalid(message) if message == "image uploads must have an image/* content type")
        );
    }

    #[test]
    fn effective_mime_coerces_media_types_for_file_send() {
        for content_type in ["image/png", "audio/ogg", "video/mp4"] {
            assert_eq!(
                effective_mime(MediaSendKind::File, Some(content_type)).expect("file mime"),
                mime::APPLICATION_OCTET_STREAM
            );
        }
    }

    #[test]
    fn effective_mime_rejects_unparseable_content_type() {
        let err = effective_mime(MediaSendKind::File, Some("not a mime type"))
            .expect_err("invalid content type should fail");

        assert!(
            matches!(err, GatewayError::Invalid(message) if message.starts_with("content_type:"))
        );
    }

    #[test]
    fn attachment_info_records_size_for_each_send_kind() {
        let image_info = attachment_info(&sized(MediaSendKind::Image, 123)).expect("image info");
        let AttachmentInfo::Image(image_info) = image_info else {
            panic!("expected image attachment info");
        };
        assert_eq!(u64::from(image_info.size.expect("image size")), 123);

        let file_info = attachment_info(&sized(MediaSendKind::File, 456)).expect("file info");
        let AttachmentInfo::File(file_info) = file_info else {
            panic!("expected file attachment info");
        };
        assert_eq!(u64::from(file_info.size.expect("file size")), 456);
    }

    /// ADR 0142 section 1: `video` and `audio` keep the declared type,
    /// parameters included, the same way `image` does.
    #[test]
    fn effective_mime_keeps_video_and_audio_types() {
        for (kind, content_type) in [
            (MediaSendKind::Video, "video/quicktime"),
            (MediaSendKind::Video, "video/mp4"),
            (MediaSendKind::Audio, "audio/ogg; codecs=opus"),
            (MediaSendKind::Audio, "audio/mpeg"),
        ] {
            assert_eq!(
                effective_mime(kind, Some(content_type))
                    .expect("matching type")
                    .as_ref(),
                content_type
            );
        }
    }

    /// A kind whose type does not match is `Invalid` (a `400`), and so is a
    /// `video` or `audio` upload with no type at all: unlike `image`, there is
    /// no default to fall back on.
    #[test]
    fn effective_mime_rejects_a_kind_that_does_not_match_its_type() {
        for (kind, content_type, expected) in [
            (
                MediaSendKind::Video,
                Some("audio/mp4"),
                "video uploads must have a video/* content type",
            ),
            (
                MediaSendKind::Video,
                Some("application/octet-stream"),
                "video uploads must have a video/* content type",
            ),
            (
                MediaSendKind::Video,
                None,
                "video uploads must have a video/* content type",
            ),
            (
                MediaSendKind::Audio,
                Some("video/mp4"),
                "audio uploads must have an audio/* content type",
            ),
            (
                MediaSendKind::Audio,
                None,
                "audio uploads must have an audio/* content type",
            ),
            (
                MediaSendKind::Image,
                Some("video/mp4"),
                "image uploads must have an image/* content type",
            ),
        ] {
            let err = effective_mime(kind, content_type).expect_err("mismatch should fail");
            assert!(
                matches!(&err, GatewayError::Invalid(message) if message == expected),
                "{kind:?} {content_type:?}: {err:?}"
            );
        }
    }

    #[test]
    fn attachment_info_records_size_for_video_and_audio() {
        let AttachmentInfo::Video(video) =
            attachment_info(&sized(MediaSendKind::Video, 789)).expect("video info")
        else {
            panic!("expected video attachment info");
        };
        assert_eq!(u64::from(video.size.expect("video size")), 789);
        let AttachmentInfo::Audio(audio) =
            attachment_info(&sized(MediaSendKind::Audio, 1011)).expect("audio info")
        else {
            panic!("expected audio attachment info");
        };
        assert_eq!(u64::from(audio.size.expect("audio size")), 1011);
    }

    #[test]
    fn attachment_info_rejects_sizes_too_large_for_matrix_metadata() {
        let err = attachment_info(&sized(MediaSendKind::File, u64::MAX))
            .expect_err("oversized attachment metadata should fail");

        assert!(
            matches!(err, GatewayError::Invalid(message) if message == "upload is too large for Matrix metadata")
        );
    }

    fn sized(kind: MediaSendKind, size_bytes: u64) -> axon_core::MediaAttachment {
        axon_core::MediaAttachment {
            kind,
            filename: "f".into(),
            content_type: None,
            size_bytes,
            body: axon_core::AttachmentBody::Bytes(Vec::new()),
            width: None,
            height: None,
            duration_ms: None,
            thumbnail: None,
        }
    }

    /// Bounds long enough that no test step runs out.
    const TEST_BOUNDS: super::MediaSendBounds = super::MediaSendBounds {
        upload: std::time::Duration::from_secs(30),
        thumbnail: std::time::Duration::from_secs(30),
        event: std::time::Duration::from_secs(30),
    };

    fn plain_media_source() -> MediaSource {
        MediaSource::Plain(OwnedMxcUri::from("mxc://example.org/abc"))
    }

    #[test]
    fn media_message_type_builds_image_without_caption() {
        let content_type: mime::Mime = "image/png".parse().expect("valid mime");
        let info = AttachmentInfo::Image(BaseImageInfo {
            size: Some(123u32.into()),
            ..BaseImageInfo::default()
        });
        let msg_type = media_message_type(
            MediaSendKind::Image,
            "cat.png".to_owned(),
            &content_type,
            plain_media_source(),
            info,
            None,
            None,
        );
        let MessageType::Image(content) = msg_type else {
            panic!("expected an image message type");
        };
        // No caption: the filename is the body, and `filename` is left unset
        // (MSC2530) — a set `filename` alongside an identical `body` would
        // make clients treat the filename as a user-written caption.
        assert_eq!(content.body, "cat.png");
        assert_eq!(content.filename, None);
        let info = content.info.expect("image info");
        assert_eq!(info.mimetype.as_deref(), Some("image/png"));
        assert_eq!(u64::from(info.size.expect("image size")), 123);
    }

    #[test]
    fn media_message_type_builds_file_with_caption() {
        let content_type: mime::Mime = "application/pdf".parse().expect("valid mime");
        let info = AttachmentInfo::File(BaseFileInfo {
            size: Some(456u32.into()),
        });
        let msg_type = media_message_type(
            MediaSendKind::File,
            "report.pdf".to_owned(),
            &content_type,
            plain_media_source(),
            info,
            Some(TextMessageEventContent::plain("quarterly report")),
            None,
        );
        let MessageType::File(content) = msg_type else {
            panic!("expected a file message type");
        };
        // A caption becomes the body, with the original filename preserved
        // separately (MSC2530) — otherwise the caption text would be lost.
        assert_eq!(content.body, "quarterly report");
        assert_eq!(content.filename.as_deref(), Some("report.pdf"));
        let info = content.info.expect("file info");
        assert_eq!(info.mimetype.as_deref(), Some("application/pdf"));
        assert_eq!(u64::from(info.size.expect("file size")), 456);
        // A plain caption carries no formatting.
        assert!(content.formatted.is_none());
    }

    #[test]
    fn media_message_type_carries_formatted_caption() {
        let content_type: mime::Mime = "image/png".parse().expect("valid mime");
        let msg_type = media_message_type(
            MediaSendKind::Image,
            "cat.png".to_owned(),
            &content_type,
            plain_media_source(),
            AttachmentInfo::Image(BaseImageInfo::default()),
            Some(TextMessageEventContent::html(
                "a **cat**",
                "a <strong>cat</strong>",
            )),
            None,
        );
        // Issue #237: the caption's HTML rides on the media event itself.
        let json = serde_json::to_value(&msg_type).expect("serialize");
        assert_eq!(json["msgtype"], "m.image");
        assert_eq!(json["body"], "a **cat**");
        assert_eq!(json["filename"], "cat.png");
        assert_eq!(json["format"], "org.matrix.custom.html");
        assert_eq!(json["formatted_body"], "a <strong>cat</strong>");
    }

    const EDIT_TARGET: &str = "$target:example.org";
    const HTML: &str = "org.matrix.custom.html";

    fn original(content: serde_json::Value) -> RoomMessageEventContent {
        serde_json::from_value(content).expect("valid room message content")
    }

    /// Run [`replacement_content`] and return the event content as JSON — the
    /// shape the homeserver and every other client receives.
    fn edit_json(
        content: serde_json::Value,
        body: &str,
        formatted: Option<Formatted<'_>>,
    ) -> serde_json::Value {
        let content = replacement_content(
            original(content),
            EDIT_TARGET.try_into().expect("valid event id"),
            body,
            formatted,
        )
        .expect("editable");
        serde_json::to_value(&content).expect("serialize")
    }

    /// An encrypted attachment descriptor, with `key_ops` in the order Ruma
    /// re-serializes it (JWK treats the list as a set) so the round trip can be
    /// compared whole.
    fn encrypted_file() -> serde_json::Value {
        json!({
            "url": "mxc://example.org/cipher",
            "key": {
                "kty": "oct",
                "key_ops": ["decrypt", "encrypt"],
                "alg": "A256CTR",
                "k": "qcHVMSgYg-71CauWBezXI5qkaRb0LuIy-Wx5kIaHMIA",
                "ext": true
            },
            "iv": "X85+XgHN+HEAAAAAAAAAAA",
            "hashes": { "sha256": "7uPH6gQjWjk8i7uD6PbyGL2B1bJwaTL1Sr1YQuT8KPY" },
            "v": "v2"
        })
    }

    #[test]
    fn bundled_preview_images_keep_the_encrypted_descriptor_and_plain_mxc_separate() {
        use axon_core::link_preview::{PreviewImage, PreviewMetadata};
        let metadata = PreviewMetadata {
            matched_url: "https://example.org".into(),
            title: Some("Example".into()),
            ..Default::default()
        };
        let image = PreviewImage {
            bytes: vec![1, 2, 3],
            mimetype: "image/png".into(),
            width: 1,
            height: 1,
        };
        let encrypted: matrix_sdk::ruma::events::room::EncryptedFile =
            serde_json::from_value(encrypted_file()).unwrap();
        let value = super::set_preview_source(
            super::preview_image_info(&metadata, &image),
            MediaSource::Encrypted(Box::new(encrypted)),
        )
        .unwrap();
        assert!(value.get("og:image").is_none());
        assert_eq!(
            value["matrix:image:encrypted"]["url"],
            "mxc://example.org/cipher"
        );
        assert_eq!(value["matrix:image:encrypted"]["key"]["alg"], "A256CTR");
        assert_eq!(value["matrix:image:size"], 3);
        let plain = super::set_preview_source(
            super::preview_image_info(&metadata, &image),
            MediaSource::Plain("mxc://example.org/plain".into()),
        )
        .unwrap();
        assert_eq!(plain["og:image"], "mxc://example.org/plain");
        assert!(plain.get("matrix:image:encrypted").is_none());
    }

    async fn preview_test_room(
        router: axum::Router,
    ) -> (matrix_sdk::Room, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = matrix_sdk::Client::builder()
            .homeserver_url(format!("http://{address}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
            .build()
            .await
            .unwrap();
        let session = serde_json::from_value::<matrix_sdk::authentication::matrix::MatrixSession>(json!({"user_id":"@preview:localhost","device_id":"PREVIEW","access_token":"test-only"})).unwrap();
        client
            .matrix_auth()
            .restore_session(session, matrix_sdk::store::RoomLoadSettings::default())
            .await
            .unwrap();
        let room = client
            .join_room_by_id(matrix_sdk::ruma::room_id!("!preview:localhost"))
            .await
            .unwrap();
        (room, server)
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn tracked_send_fences_preparation_and_dispatch_timeouts() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use std::time::Duration;

        use axum::{http::StatusCode, response::IntoResponse, routing, Json, Router};
        use matrix_sdk::ruma::events::room::encryption::RoomEncryptionEventContent;
        use uuid::Uuid;

        let members = Arc::new(AtomicUsize::new(0));
        let sends = Arc::new(AtomicUsize::new(0));
        let router = Router::new()
            .route(
                "/_matrix/client/v3/rooms/{room_id}/join",
                routing::post(|| async { Json(json!({"room_id":"!preview:localhost"})) }),
            )
            .route(
                "/_matrix/client/v3/rooms/{room_id}/members",
                routing::get({
                    let members = members.clone();
                    move || {
                        members.fetch_add(1, Ordering::SeqCst);
                        std::future::pending::<StatusCode>()
                    }
                }),
            )
            .route(
                "/_matrix/client/v3/rooms/{room_id}/send/{event_type}/{txn}",
                routing::put({
                    let sends = sends.clone();
                    move |axum::extract::Path((_, _, txn)): axum::extract::Path<(String, String, String)>| {
                        let sends = sends.clone();
                        async move {
                            assert_eq!(txn, "axon-test-txn");
                            match sends.fetch_add(1, Ordering::SeqCst) {
                                0 => (StatusCode::TOO_MANY_REQUESTS,
                                    Json(json!({"errcode":"M_LIMIT_EXCEEDED","error":"slow down","retry_after_ms":1500})),
                                ).into_response(),
                                1 => std::future::pending().await,
                                _ => Json(json!({"event_id":"$sent:localhost"})).into_response(),
                            }
                        }
                    }
                }),
            );
        let (room, server) = preview_test_room(router.clone()).await;
        let store = axon_store::Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let manager =
            crate::manager::ClientManager::new(store.clone(), axon_core::SyncConfig::default());
        let account_id = Uuid::new_v4();
        manager.inject_for_test(account_id, room.client()).await;
        let (live, _) = tokio::sync::broadcast::channel(16);
        let gateway = super::SdkGateway::new(manager.clone(), store, live);
        let send = || {
            gateway.send_message(
                account_id,
                room.room_id().as_str(),
                "hello",
                None,
                Relation::default(),
                Some(("axon-test-txn", Duration::from_millis(300))),
            )
        };

        let lease = manager.lock_client_requests(account_id).await;
        assert!(
            matches!(send().await, Err(GatewayError::SendRejected(error))
            if matches!(*error, GatewayError::Timeout(_)))
        );
        let sticker = axon_core::image_pack::Sticker {
            body: "sticker".into(),
            url: "mxc://localhost/sticker".into(),
            info: json!({}),
        };
        assert!(matches!(gateway.send_sticker(
            account_id, room.room_id().as_str(), &sticker, Relation::default(),
            Some(("axon-test-txn", Duration::from_millis(300))),
        ).await, Err(GatewayError::SendRejected(error)) if matches!(*error, GatewayError::Timeout(_))));
        drop(lease);

        room.update_room_info(|mut info| {
            info.set_encryption_event(Some(
                RoomEncryptionEventContent::with_recommended_defaults().into(),
            ));
            info.mark_encryption_state_synced();
            info.mark_members_missing();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        assert!(
            matches!(send().await, Err(GatewayError::SendRejected(error))
            if matches!(*error, GatewayError::Timeout(_)))
        );
        assert_eq!(members.load(Ordering::SeqCst), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 0);

        // A separate SDK client supplies a plaintext room. Encryption evidence
        // in the first client's room cannot be cleared.
        let (plain_room, plain_server) = preview_test_room(router).await;
        plain_room
            .update_room_info(|mut info| {
                info.mark_encryption_state_synced();
                (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
            })
            .await;
        manager
            .inject_for_test(account_id, plain_room.client())
            .await;
        let refused = send().await;
        assert!(
            matches!(&refused, Err(GatewayError::SendRejected(error))
            if matches!(**error, GatewayError::SendRateLimited(Some(delay))
                if delay == Duration::from_millis(1500))),
            "{refused:?}",
        );
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert!(matches!(send().await, Err(GatewayError::Timeout(_))));
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        assert_eq!(send().await.unwrap(), "$sent:localhost");
        plain_server.abort();
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_poll_event_is_sent_as_its_own_type_and_checked_first() {
        use axon_core::poll::{Answer, Definition, Outgoing};
        use axum::{extract::Path, routing, Json, Router};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        use uuid::Uuid;

        let sends = Arc::new(Mutex::new(Vec::new()));
        let seen = sends.clone();
        let router = Router::new()
            .route(
                "/_matrix/client/v3/rooms/{room_id}/join",
                routing::post(|| async { Json(json!({"room_id":"!preview:localhost"})) }),
            )
            .route(
                "/_matrix/client/v3/rooms/{room_id}/send/{event_type}/{txn}",
                routing::put(
                    move |Path((_, kind, txn)): Path<(String, String, String)>,
                          Json(content): Json<serde_json::Value>| async move {
                        seen.lock().unwrap().push((kind, txn, content));
                        Json(json!({"event_id":"$sent:localhost"}))
                    },
                ),
            );
        let (room, server) = preview_test_room(router).await;
        room.update_room_info(|mut info| {
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        let store = axon_store::Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let manager =
            crate::manager::ClientManager::new(store.clone(), axon_core::SyncConfig::default());
        let account_id = Uuid::new_v4();
        manager.inject_for_test(account_id, room.client()).await;
        let (live, _) = tokio::sync::broadcast::channel(16);
        let gateway = super::SdkGateway::new(manager, store, live);
        let send = |event, tracked| {
            gateway.send_poll_event(account_id, room.room_id().as_str(), event, tracked)
        };

        let end = Outgoing::End {
            poll: "$poll",
            text: "over",
        };
        let tracked = Some(("axon-test-txn", Duration::from_secs(5)));
        assert_eq!(send(end, tracked).await.unwrap(), "$sent:localhost");
        assert_eq!(send(end, None).await.unwrap(), "$sent:localhost");
        {
            let sent = sends.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].1, "axon-test-txn");
            for (kind, _, content) in sent.iter() {
                assert_eq!(kind, "org.matrix.msc3381.poll.end");
                assert_eq!(content, &end.content());
            }
        }

        let poll = |question: String| Definition {
            question,
            answers: vec![Answer {
                id: "a".into(),
                text: "Soup".into(),
            }],
            disclosed: true,
            max_selections: 1,
        };
        // The text is in the event twice, so half the budget is too much.
        let long = poll("x".repeat(21_000));
        let too_large = Outgoing::Start {
            poll: &long,
            relation: Relation::default(),
        };
        assert!(matches!(
            send(too_large, tracked).await,
            Err(GatewayError::EventTooLarge)
        ));
        let short = poll("Lunch?".into());
        let bad_reply = Outgoing::Start {
            poll: &short,
            relation: Relation {
                reply_to: Some("nope"),
                thread_root: None,
            },
        };
        assert!(matches!(
            send(bad_reply, tracked).await,
            Err(GatewayError::Invalid(_))
        ));
        assert_eq!(sends.lock().unwrap().len(), 2);
        server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn outgoing_key_report_requires_matching_ciphertext_for_a_transaction() {
        use axum::{
            extract::Path, http::StatusCode, response::IntoResponse, routing, Json, Router,
        };
        use matrix_sdk::ruma::api::client::message::send_message_event;
        use matrix_sdk_base::crypto::RoomKeyWithheld;
        use std::sync::{Arc, Mutex};

        let lookups = Arc::new(Mutex::new(Vec::new()));
        let requested = lookups.clone();
        let router = Router::new()
            .route(
                "/_matrix/client/v3/rooms/{room_id}/join",
                routing::post(|| async { Json(json!({"room_id":"!preview:localhost"})) }),
            )
            .route(
                "/_matrix/client/v3/rooms/{room_id}/event/{event_id}",
                routing::get(move |Path((room_id, event_id)): Path<(String, String)>| {
                    requested.lock().unwrap().push(event_id.clone());
                    async move {
                        if event_id == "$timeout" {
                            return std::future::pending().await;
                        }
                        if event_id == "$unavailable" {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(
                                    json!({"errcode": "M_NOT_FOUND", "error": "event unavailable"}),
                                ),
                            )
                                .into_response();
                        }
                        let ciphertext = if event_id == "$match" {
                            "this-attempt"
                        } else {
                            "earlier-attempt"
                        };
                        Json(json!({
                            "type": "m.room.encrypted",
                            "room_id": room_id,
                            "event_id": event_id,
                            "sender": "@preview:localhost",
                            "origin_server_ts": 1,
                            "content": { "ciphertext": ciphertext }
                        }))
                        .into_response()
                    }
                }),
            );
        let (room, server) = preview_test_room(router).await;
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let store = axon_store::Store::connect(&url, 5).await.unwrap();
        let account = store
            .upsert_account(
                &format!("@withheld-{}:localhost", uuid::Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap();
        let account_id = account.account_id;
        let manager =
            crate::manager::ClientManager::new(store.clone(), axon_core::SyncConfig::default());
        let (live, _) = tokio::sync::broadcast::channel(16);
        let gateway = super::SdkGateway::new(manager, store.clone(), live);

        for (event_id, expected) in [
            ("$match", Some((3, 2))),
            ("$replay", None),
            ("$unavailable", None),
            ("$timeout", None),
        ] {
            // Inject the send acknowledgement and its SDK report. The replay
            // verification still uses the real SDK HTTP client and store.
            let sent = super::SendMessageLikeEventResult {
                response: send_message_event::v3::Response::new(event_id.try_into().unwrap()),
                encryption_info: None,
                room_key_withheld: Some(RoomKeyWithheld {
                    device_count: 3,
                    user_count: 2,
                }),
                withheld_transaction_ciphertext: Some("this-attempt".into()),
            };
            assert_eq!(
                gateway
                    .finish_outgoing_send(account_id, &room, sent, true)
                    .await,
                event_id
            );
            assert_eq!(
                store
                    .outgoing_room_key_withheld(account_id, room.room_id().as_str(), event_id)
                    .await
                    .unwrap(),
                expected,
                "{event_id}"
            );
        }
        assert_eq!(
            *lookups.lock().unwrap(),
            ["$match", "$replay", "$unavailable", "$timeout"]
        );
        store.delete_account_row(account_id).await.unwrap();
        server.abort();
    }

    /// ADR 0143 section 6: an upload refused as too large is told apart and
    /// recorded against the account. The homeserver's (or a proxy's) `413`,
    /// whatever its body, asks for a fresh lookup; the SDK's own refusal
    /// against the `m.upload.size` it cached caps the advertised limit at
    /// that size, since no lookup changes it; another failure records
    /// nothing. A thumbnail's refusal is recorded before it is dropped.
    #[tokio::test]
    async fn an_upload_refused_as_too_large_is_its_own_error_and_is_recorded() {
        use crate::upload_limits::{HomeserverUploadLimitCache, Lookup, Read, UploadRefusals};
        use axum::{http::StatusCode, response::IntoResponse, Json, Router};
        use tokio::time::Instant;
        use uuid::Uuid;

        const GIB: u64 = 1024 * 1024 * 1024;
        // What the account's next read finds: the refresh a 413 asks for,
        // or the SDK's limit.
        let refreshes = Read {
            max_bytes: Some(GIB),
            start_refresh: true,
        };
        let capped = Read {
            max_bytes: Some(2),
            start_refresh: false,
        };
        let untouched = Read {
            max_bytes: Some(GIB),
            start_refresh: false,
        };
        for (upload_size, upload_status, thumbnail, expected) in [
            // A reverse proxy's HTML 413.
            (GIB, StatusCode::PAYLOAD_TOO_LARGE, false, &refreshes),
            (GIB, StatusCode::PAYLOAD_TOO_LARGE, true, &refreshes),
            // The SDK refuses before sending: 3 bytes over a 2-byte limit.
            (2, StatusCode::OK, false, &capped),
            (2, StatusCode::OK, true, &capped),
            // Another refusal. (Not a 5xx: the SDK retries those.)
            (GIB, StatusCode::FORBIDDEN, false, &untouched),
        ] {
            let router = Router::new().fallback(move |uri: axum::http::Uri| async move {
                let path = uri.path();
                if path.contains("/join") {
                    return Json(json!({"room_id":"!preview:localhost"})).into_response();
                }
                if path.ends_with("/media/config") {
                    return Json(json!({"m.upload.size": upload_size})).into_response();
                }
                if upload_status == StatusCode::OK {
                    return Json(json!({"content_uri":"mxc://localhost/uploaded"})).into_response();
                }
                (
                    upload_status,
                    "<html><body>413 Request Entity Too Large</body></html>",
                )
                    .into_response()
            });
            let (room, server) = preview_test_room(router).await;
            let case = format!("{upload_size} / {upload_status} / thumbnail {thumbnail}");

            // The account's limit is known and fresh.
            let cache = HomeserverUploadLimitCache::default();
            let account = Uuid::new_v4();
            let identity = crate::manager::ClientGeneration(1);
            assert!(cache.read(account, identity, Instant::now()).start_refresh);
            cache.finish(account, identity, Lookup::Answered(GIB), Instant::now());
            let refusals = UploadRefusals::for_identity(cache.clone(), account, identity);

            if thumbnail {
                let dropped = super::upload_thumbnail(
                    &room,
                    axon_core::MediaThumbnail {
                        bytes: b"abc".to_vec(),
                        mimetype: "image/png".into(),
                        width: 1,
                        height: 1,
                    },
                    false,
                    std::time::Duration::from_secs(10),
                    &refusals,
                )
                .await;
                assert!(dropped.is_none(), "{case}: the event goes without it");
            } else {
                let error = super::upload_media_source_with_encryption(
                    &room,
                    &mime::APPLICATION_OCTET_STREAM,
                    b"abc".to_vec(),
                    false,
                    &refusals,
                )
                .await
                .expect_err("the upload is refused");
                assert_eq!(
                    matches!(error, GatewayError::UploadTooLarge(_)),
                    expected != &untouched,
                    "{case}: {error:?}"
                );
            }
            assert_eq!(
                &cache.read(account, identity, Instant::now()),
                expected,
                "{case}"
            );
            server.abort();
        }
    }

    #[tokio::test]
    async fn preview_media_replies_keep_sdk_mentions_and_thread_semantics() {
        use axum::{response::IntoResponse, Json, Router};
        async fn handler(uri: axum::http::Uri) -> axum::response::Response {
            if uri.path().contains("/join") {
                return Json(json!({"room_id":"!preview:localhost"})).into_response();
            }
            let own = uri.path().contains("own");
            let threaded = uri.path().contains("thread");
            let target = if own {
                "$own:localhost"
            } else if threaded {
                "$thread:localhost"
            } else {
                "$reply:localhost"
            };
            let mut event = json!({"room_id":"!preview:localhost", "type":"m.room.message", "event_id":target,
                "sender": if own {"@preview:localhost"} else {"@other:localhost"}, "origin_server_ts":1,
                "content":{"msgtype":"m.text","body":"original"}});
            if threaded {
                event["content"]["m.relates_to"] =
                    json!({"rel_type":"m.thread","event_id":"$root:localhost"});
            }
            Json(event).into_response()
        }
        let (room, server) = preview_test_room(Router::new().fallback(handler)).await;
        for (reply_to, thread_root, expected) in [
            (Some("$reply:localhost"), None, Some("@other:localhost")),
            (Some("$own:localhost"), None, None),
            (
                Some("$thread:localhost"),
                Some("$root:localhost"),
                Some("@other:localhost"),
            ),
            (None, Some("$root:localhost"), None),
        ] {
            let media = RoomMessageEventContent::new(media_message_type(
                MediaSendKind::File,
                "file.txt".into(),
                &mime::APPLICATION_OCTET_STREAM,
                plain_media_source(),
                attachment_info(&sized(MediaSendKind::File, 3)).unwrap(),
                Some(TextMessageEventContent::plain("caption")),
                None,
            ));
            let content = super::media_content_with_relation(
                &room,
                media,
                Relation {
                    reply_to,
                    thread_root,
                },
            )
            .await
            .unwrap();
            let content = serde_json::to_value(content).unwrap();
            assert_eq!(content["body"], "caption");
            if let Some(user) = expected {
                assert_eq!(content["m.mentions"]["user_ids"], json!([user]));
            } else {
                assert!(content["m.mentions"]["user_ids"]
                    .as_array()
                    .is_none_or(|users| users.is_empty()));
            }
            if let Some(root) = thread_root {
                assert_eq!(content["m.relates_to"]["event_id"], root);
            }
            if let Some(reply) = reply_to {
                assert_eq!(content["m.relates_to"]["m.in_reply_to"]["event_id"], reply);
            } else {
                assert!(content["m.relates_to"].get("m.in_reply_to").is_none());
            }
        }
        server.abort();
    }

    /// ADR 0142 section 1 through the real send paths: each kind, sent with
    /// each relation shape, reaches the homeserver with the event type the
    /// kind names and the mimetype `effective_mime` chose, with its
    /// dimensions and duration (section 4). Every shape `send_attachment`
    /// could express (no relation, a reply, a reply inside a thread) sends
    /// exactly what it sent (section 6); a thread member has no fallback
    /// `m.in_reply_to`. A kind that does not match its type fails before
    /// anything is uploaded.
    #[tokio::test]
    async fn send_media_sends_the_event_type_its_kind_names_on_every_relation_path() {
        use axum::{
            body::Bytes, extract::State, http::Method, http::StatusCode, response::IntoResponse,
            Json, Router,
        };
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Seen {
            uploads: Vec<String>,
            sent: Vec<serde_json::Value>,
        }
        async fn handler(
            State(seen): State<Arc<Mutex<Seen>>>,
            method: Method,
            uri: axum::http::Uri,
            headers: axum::http::HeaderMap,
            body: Bytes,
        ) -> axum::response::Response {
            let path = uri.path();
            if path.contains("/join") {
                return Json(json!({"room_id":"!preview:localhost"})).into_response();
            }
            if path.ends_with("/media/config") {
                return Json(json!({"m.upload.size": 1024})).into_response();
            }
            if path.contains("/media/") && path.ends_with("/upload") {
                let content_type = headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock().unwrap().uploads.push(content_type);
                return Json(json!({"content_uri":"mxc://localhost/uploaded"})).into_response();
            }
            if method == Method::PUT && path.contains("/send/m.room.message/") {
                let content: serde_json::Value = serde_json::from_slice(&body).unwrap();
                seen.lock().unwrap().sent.push(content);
                return Json(json!({"event_id":"$sent:localhost"})).into_response();
            }
            if path.contains("/event/") {
                let threaded = path.contains("thread");
                let mut event = json!({"room_id":"!preview:localhost", "type":"m.room.message",
                    "event_id": if threaded {"$thread:localhost"} else {"$reply:localhost"},
                    "sender":"@other:localhost", "origin_server_ts":1,
                    "content":{"msgtype":"m.text","body":"original"}});
                if threaded {
                    event["content"]["m.relates_to"] =
                        json!({"rel_type":"m.thread","event_id":"$root:localhost"});
                }
                return Json(event).into_response();
            }
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode":"M_NOT_FOUND","error":"absent"})),
            )
                .into_response()
        }

        let seen = Arc::new(Mutex::new(Seen::default()));
        let (room, server) =
            preview_test_room(Router::new().fallback(handler).with_state(seen.clone())).await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;

        let relations = [
            (None, None),
            (Some("$reply:localhost"), None),
            (None, Some("$root:localhost")),
            (Some("$thread:localhost"), Some("$root:localhost")),
        ];
        for (kind, declared, msgtype, mimetype) in [
            (MediaSendKind::Image, "image/jpeg", "m.image", "image/jpeg"),
            (
                MediaSendKind::Video,
                "video/quicktime",
                "m.video",
                "video/quicktime",
            ),
            (MediaSendKind::Audio, "audio/ogg", "m.audio", "audio/ogg"),
            (
                MediaSendKind::File,
                "application/pdf",
                "m.file",
                "application/pdf",
            ),
            // A video staged as `file`, as every client did before the
            // `video` kind: unchanged, an `m.file` declared as octet-stream.
            (
                MediaSendKind::File,
                "video/quicktime",
                "m.file",
                "application/octet-stream",
            ),
        ] {
            for (reply_to, thread_root) in relations {
                let relation = Relation {
                    reply_to,
                    thread_root,
                };
                let visual = matches!(kind, MediaSendKind::Image | MediaSendKind::Video);
                let timed = matches!(kind, MediaSendKind::Video | MediaSendKind::Audio);
                let attachment = axon_core::MediaAttachment {
                    kind,
                    filename: "IMG_9306.mov".into(),
                    content_type: Some(declared.into()),
                    size_bytes: 3,
                    body: axon_core::AttachmentBody::Bytes(vec![1, 2, 3]),
                    width: visual.then_some(1920),
                    height: visual.then_some(1080),
                    duration_ms: timed.then_some(31_250),
                    thumbnail: None,
                };
                // What matrix-sdk's `send_attachment` sent for the same input,
                // for every shape it could express (not a thread member,
                // #266): the hand-built send must match it field for field.
                let expected = if super::thread_member_root(relation).unwrap().is_none() {
                    let config = matrix_sdk::attachment::AttachmentConfig::new()
                        .info(super::attachment_info(&attachment).unwrap())
                        .caption(Some(TextMessageEventContent::plain("caption")))
                        .reply(super::attachment_reply(relation).unwrap());
                    room.send_attachment(
                        attachment.filename.clone(),
                        &super::effective_mime(kind, Some(declared)).unwrap(),
                        attachment.body.clone().into_bytes().unwrap(),
                        config,
                    )
                    .await
                    .unwrap();
                    let mut seen = seen.lock().unwrap();
                    seen.uploads.pop().expect("the SDK's upload");
                    Some(seen.sent.pop().expect("the SDK's event"))
                } else {
                    None
                };
                let event_id = super::send_media_in_room(
                    (&room, uuid::Uuid::nil()),
                    attachment.into(),
                    Some("caption"),
                    None,
                    Relation {
                        reply_to,
                        thread_root,
                    },
                    None,
                    super::MediaClock::start(TEST_BOUNDS),
                )
                .await
                .unwrap_or_else(|e| panic!("{kind:?} {reply_to:?} {thread_root:?}: {e:?}"));
                assert_eq!(event_id.response.event_id.as_str(), "$sent:localhost");

                let (upload, content) = {
                    let mut seen = seen.lock().unwrap();
                    (
                        seen.uploads.pop().expect("one upload"),
                        seen.sent.pop().expect("one event"),
                    )
                };
                let case = format!("{kind:?} {declared} {reply_to:?} {thread_root:?}");
                assert_eq!(upload, mimetype, "{case}");
                assert_eq!(content["msgtype"], msgtype, "{case}");
                assert_eq!(content["info"]["mimetype"], mimetype, "{case}");
                assert_eq!(content["info"]["size"], 3, "{case}");
                assert_eq!(content["body"], "caption", "{case}");
                assert_eq!(content["filename"], "IMG_9306.mov", "{case}");
                assert_eq!(content["url"], "mxc://localhost/uploaded", "{case}");
                if let Some(expected) = expected {
                    assert_eq!(content, expected, "{case}: differs from send_attachment");
                }
                let info = &content["info"];
                if visual {
                    assert_eq!(
                        (&info["w"], &info["h"]),
                        (&json!(1920), &json!(1080)),
                        "{case}"
                    );
                } else {
                    assert!(info.get("w").is_none() && info.get("h").is_none(), "{case}");
                }
                if timed {
                    assert_eq!(info["duration"], 31_250, "{case}");
                } else {
                    assert!(info.get("duration").is_none(), "{case}");
                }
                match (reply_to, thread_root) {
                    (None, None) => assert!(content.get("m.relates_to").is_none(), "{case}"),
                    (Some(reply), None) => {
                        assert_eq!(content["m.relates_to"]["m.in_reply_to"]["event_id"], reply);
                        assert!(content["m.relates_to"].get("rel_type").is_none(), "{case}");
                    }
                    (None, Some(root)) => {
                        assert_eq!(content["m.relates_to"]["rel_type"], "m.thread", "{case}");
                        assert_eq!(content["m.relates_to"]["event_id"], root, "{case}");
                        assert!(
                            content["m.relates_to"].get("m.in_reply_to").is_none(),
                            "{case}"
                        );
                    }
                    (Some(reply), Some(root)) => {
                        assert_eq!(content["m.relates_to"]["rel_type"], "m.thread", "{case}");
                        assert_eq!(content["m.relates_to"]["event_id"], root, "{case}");
                        assert_eq!(content["m.relates_to"]["m.in_reply_to"]["event_id"], reply);
                    }
                }
            }
        }

        // A mismatch fails on both paths before anything reaches the
        // homeserver.
        for (reply_to, thread_root) in relations {
            for (kind, declared) in [
                (MediaSendKind::Video, Some("audio/mp4")),
                (MediaSendKind::Audio, Some("video/mp4")),
                (MediaSendKind::Video, None),
            ] {
                let attachment = axon_core::MediaAttachment {
                    kind,
                    filename: "clip".into(),
                    content_type: declared.map(Into::into),
                    size_bytes: 3,
                    body: axon_core::AttachmentBody::Bytes(vec![1, 2, 3]),
                    width: None,
                    height: None,
                    duration_ms: None,
                    thumbnail: None,
                };
                let err = super::send_media_in_room(
                    (&room, uuid::Uuid::nil()),
                    attachment.into(),
                    None,
                    None,
                    Relation {
                        reply_to,
                        thread_root,
                    },
                    None,
                    super::MediaClock::start(TEST_BOUNDS),
                )
                .await
                .expect_err("a mismatched kind fails");
                assert!(matches!(err, GatewayError::Invalid(_)), "{err:?}");
            }
        }
        let seen = seen.lock().unwrap();
        assert!(seen.uploads.is_empty() && seen.sent.is_empty());
        drop(seen);
        server.abort();
    }

    /// The #1241 review: the Matrix transaction id carries a stable hash of
    /// the room, so the same `txn_id` in two rooms is two transactions even
    /// on a homeserver that keys on the device alone.
    #[test]
    fn media_transaction_ids_are_stable_and_per_room() {
        let a = matrix_sdk::ruma::room_id!("!a:example.org");
        let b = matrix_sdk::ruma::room_id!("!b:example.org");
        let id = super::media_transaction_id(a, "t-1");
        assert_eq!(id, super::media_transaction_id(a, "t-1"), "stable");
        assert_ne!(id, super::media_transaction_id(b, "t-1"), "per room");
        assert_ne!(id, super::media_transaction_id(a, "t-2"), "per txn_id");
        let id = id.to_string();
        assert!(
            id.starts_with("axon-media-") && id.ends_with("-t-1"),
            "{id}"
        );
        // The longest client id still fits Matrix's 255-byte limit.
        assert!(
            super::media_transaction_id(a, &"x".repeat(64))
                .as_str()
                .len()
                <= 255
        );
    }

    /// The #1241 review, round 3: a thumbnail that alone takes a
    /// preview-aware event over the content limit is dropped, not allowed to
    /// fail the send; an event over the limit without it still fails, and one
    /// within it keeps its thumbnail.
    #[test]
    fn a_thumbnail_is_dropped_when_it_alone_makes_the_event_too_large() {
        let room = matrix_sdk::ruma::room_id!("!r:example.org");
        let event = |body_len: usize| {
            json!({
                "msgtype": "m.image",
                "body": "x".repeat(body_len),
                "url": "mxc://example.org/original",
                "info": {
                    "mimetype": "image/png",
                    "thumbnail_url": "mxc://example.org/thumb",
                    "thumbnail_info": {"w": 800, "h": 600, "mimetype": "image/jpeg", "size": 1, "pad": "p".repeat(400)},
                },
            })
        };
        let size = |v: &serde_json::Value| serde_json::to_vec(v).unwrap().len();
        let limit = axon_core::link_preview::MAX_CONTENT_BYTES;
        let base = size(&event(0));

        let mut fits = event(limit - base - 10);
        super::check_preview_content(room, &mut fits).expect("within the limit");
        assert!(
            fits["info"].get("thumbnail_info").is_some(),
            "a fitting event keeps its thumbnail"
        );

        let mut over_by_thumb = event(limit - base + 100);
        super::check_preview_content(room, &mut over_by_thumb)
            .expect("the thumbnail is dropped instead of failing the send");
        assert!(over_by_thumb["info"].get("thumbnail_info").is_none());
        assert!(over_by_thumb["info"].get("thumbnail_url").is_none());
        assert_eq!(over_by_thumb["info"]["mimetype"], "image/png");

        let mut over_anyway = event(limit + 100);
        assert!(matches!(
            super::check_preview_content(room, &mut over_anyway),
            Err(GatewayError::EventTooLarge)
        ));
    }

    /// How the thumbnail test's homeserver treats an upload of
    /// [`THUMB_LEN`] bytes, which only the thumbnail has.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum ThumbUpload {
        Accept,
        Reject,
        Slow,
        /// Accept it, but answer with a URI too long to embed.
        OddUri,
    }

    const THUMB_LEN: usize = 7;

    #[derive(Default)]
    struct ThumbSeen {
        encrypted: bool,
        mode: Option<ThumbUpload>,
        /// How long the original's upload and the event send take.
        original_delay: std::time::Duration,
        send_delay: std::time::Duration,
        /// (content type, body length) of each upload.
        uploads: Vec<(String, usize)>,
        /// (request path, content) of each event.
        sent: Vec<(String, serde_json::Value)>,
    }

    async fn thumb_handler(
        axum::extract::State(seen): axum::extract::State<
            std::sync::Arc<std::sync::Mutex<ThumbSeen>>,
        >,
        method: axum::http::Method,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        use axum::{http::StatusCode, response::IntoResponse, Json};
        let path = uri.path();
        if path.contains("/join") {
            return Json(json!({"room_id":"!preview:localhost"})).into_response();
        }
        if path.contains("/state/m.room.encryption") && seen.lock().unwrap().encrypted {
            return Json(json!({"algorithm":"m.megolm.v1.aes-sha2"})).into_response();
        }
        if path.ends_with("/media/config") {
            return Json(json!({"m.upload.size": 1024})).into_response();
        }
        if path.contains("/media/") && path.ends_with("/upload") {
            let content_type = headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let mode = {
                let mut seen = seen.lock().unwrap();
                seen.uploads.push((content_type, body.len()));
                seen.mode.unwrap_or(ThumbUpload::Accept)
            };
            if body.len() == THUMB_LEN {
                match mode {
                    ThumbUpload::Accept => {}
                    ThumbUpload::Reject => {
                        return (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            Json(json!({"errcode":"M_TOO_LARGE","error":"no"})),
                        )
                            .into_response()
                    }
                    ThumbUpload::Slow => {
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await
                    }
                    ThumbUpload::OddUri => {
                        let uri = format!("mxc://localhost/{}", "a".repeat(4096));
                        return Json(json!({"content_uri": uri})).into_response();
                    }
                }
                return Json(json!({"content_uri":"mxc://localhost/thumb"})).into_response();
            }
            let delay = seen.lock().unwrap().original_delay;
            tokio::time::sleep(delay).await;
            return Json(json!({"content_uri":"mxc://localhost/original"})).into_response();
        }
        if method == axum::http::Method::PUT && path.contains("/send/m.room.message/") {
            let delay = seen.lock().unwrap().send_delay;
            tokio::time::sleep(delay).await;
            let content: serde_json::Value = serde_json::from_slice(&body).unwrap();
            seen.lock().unwrap().sent.push((path.to_owned(), content));
            return Json(json!({"event_id":"$sent:localhost"})).into_response();
        }
        (
            StatusCode::NOT_FOUND,
            Json(json!({"errcode":"M_NOT_FOUND","error":"absent"})),
        )
            .into_response()
    }

    fn with_thumbnail(kind: MediaSendKind, content_type: &str) -> axon_core::MediaAttachment {
        axon_core::MediaAttachment {
            kind,
            filename: "clip".into(),
            content_type: Some(content_type.into()),
            size_bytes: 3,
            body: axon_core::AttachmentBody::Bytes(vec![1, 2, 3]),
            width: None,
            height: None,
            duration_ms: None,
            thumbnail: Some(axon_core::MediaThumbnail {
                bytes: vec![9; THUMB_LEN],
                mimetype: "image/jpeg".into(),
                width: 80,
                height: 60,
            }),
        }
    }

    #[tokio::test]
    async fn media_send_checks_fresh_encryption_before_uploading_the_image_and_thumbnail() {
        use std::sync::{Arc, Mutex};

        let seen = Arc::new(Mutex::new(ThumbSeen::default()));
        let (room, server) = preview_test_room(
            axum::Router::new()
                .fallback(thumb_handler)
                .with_state(seen.clone()),
        )
        .await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        assert!(!room.latest_encryption_state().await.unwrap().is_encrypted());
        seen.lock().unwrap().encrypted = true;

        let mut attachment = with_thumbnail(MediaSendKind::Image, "image/png");
        let thumbnail = attachment.thumbnail.take();
        let mut send = axon_core::MediaSend::from(attachment);
        send.image = Some(Box::pin(async move {
            axon_core::SendImageMetadata {
                dimensions: Some((1200, 900)),
                thumbnail,
            }
        }));
        // The mock stops at Matrix's key exchange. Both uploads have already
        // happened by then and must have used the encrypted media path.
        let _ = super::send_media_in_room(
            (&room, uuid::Uuid::nil()),
            send,
            None,
            None,
            Relation::default(),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await;
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.uploads,
            [
                ("application/octet-stream".into(), 3),
                ("application/octet-stream".into(), THUMB_LEN),
            ]
        );
        assert!(seen.sent.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn image_inspection_overlaps_upload_and_can_fall_back_to_dimensions_only() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let seen = Arc::new(Mutex::new(ThumbSeen::default()));
        let (room, server) = preview_test_room(
            axum::Router::new()
                .fallback(thumb_handler)
                .with_state(seen.clone()),
        )
        .await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        let mut attachment = with_thumbnail(MediaSendKind::Image, "image/png");
        attachment.thumbnail = None;
        let mut send = axon_core::MediaSend::from(attachment);
        let observer = seen.clone();
        send.image = Some(Box::pin(async move {
            // A busy thumbnailer still returns dimensions. It also waits for
            // evidence of the upload, so a sequential handoff would time out.
            tokio::time::timeout(Duration::from_secs(2), async {
                while observer.lock().unwrap().uploads.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the upload proceeded while inspection was pending");
            axon_core::SendImageMetadata {
                dimensions: Some((1200, 900)),
                thumbnail: None,
            }
        }));
        super::send_media_in_room(
            (&room, uuid::Uuid::nil()),
            send,
            None,
            None,
            Relation::default(),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.uploads, [("image/png".into(), 3)]);
        assert_eq!(seen.sent[0].1["info"]["w"], 1200);
        assert_eq!(seen.sent[0].1["info"]["h"], 900);
        assert!(seen.sent[0].1["info"].get("thumbnail_info").is_none());
        server.abort();
    }

    /// Inspection that is still running at the upload step's deadline, after
    /// the original has uploaded, is given up: the send goes on without its
    /// metadata, so inspection can never carry the send past section 8's sum.
    #[tokio::test]
    async fn image_inspection_ends_at_the_upload_steps_bound() {
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let seen = Arc::new(Mutex::new(ThumbSeen::default()));
        let (room, server) = preview_test_room(
            axum::Router::new()
                .fallback(thumb_handler)
                .with_state(seen.clone()),
        )
        .await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        let mut attachment = with_thumbnail(MediaSendKind::Image, "image/png");
        attachment.thumbnail = None;
        let mut send = axon_core::MediaSend::from(attachment);
        send.image = Some(Box::pin(async {
            // Inside inspection's own 5 s, but past the upload step's bound.
            tokio::time::sleep(Duration::from_secs(3)).await;
            axon_core::SendImageMetadata {
                dimensions: Some((1200, 900)),
                thumbnail: None,
            }
        }));
        let bounds = super::MediaSendBounds {
            upload: Duration::from_millis(500),
            ..TEST_BOUNDS
        };
        let started = std::time::Instant::now();
        super::send_media_in_room(
            (&room, uuid::Uuid::nil()),
            send,
            None,
            None,
            Relation::default(),
            None,
            super::MediaClock::start(bounds),
        )
        .await
        .expect("slow inspection does not fail the send");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "the send waited for inspection past the upload bound: {elapsed:?}"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.uploads, [("image/png".into(), 3)]);
        assert!(
            seen.sent[0].1["info"].get("w").is_none(),
            "{}",
            seen.sent[0].1
        );
        server.abort();
    }

    /// ADR 0142 section 6: a thumbnail is uploaded after the original and
    /// attached as `thumbnail_url` and `thumbnail_info`; a rejected or slow
    /// thumbnail upload sends the event without `thumbnail_*` instead of
    /// failing it; `m.audio` never gets one; and a `txn_id` becomes the
    /// Matrix transaction id, on the plain and the preview-aware path.
    #[tokio::test]
    async fn a_thumbnail_is_attached_best_effort_and_txn_id_is_the_transaction_id() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(ThumbSeen::default()));
        let (room, server) = preview_test_room(
            axum::Router::new()
                .fallback(thumb_handler)
                .with_state(seen.clone()),
        )
        .await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        let take = |seen: &std::sync::Arc<std::sync::Mutex<ThumbSeen>>| {
            let mut seen = seen.lock().unwrap();
            let uploads = std::mem::take(&mut seen.uploads);
            let (path, content) = seen.sent.pop().expect("one event");
            assert!(seen.sent.is_empty());
            (uploads, path, content)
        };

        for (kind, content_type, msgtype) in [
            (MediaSendKind::Image, "image/png", "m.image"),
            (MediaSendKind::Video, "video/mp4", "m.video"),
            (MediaSendKind::File, "application/pdf", "m.file"),
        ] {
            seen.lock().unwrap().mode = Some(ThumbUpload::Accept);
            super::send_media_in_room(
                (&room, uuid::Uuid::nil()),
                with_thumbnail(kind, content_type).into(),
                None,
                None,
                Relation::default(),
                Some("abc-123"),
                super::MediaClock::start(TEST_BOUNDS),
            )
            .await
            .unwrap();
            let (uploads, path, content) = take(&seen);
            assert_eq!(
                uploads,
                [
                    (content_type.to_owned(), 3),
                    ("image/jpeg".to_owned(), THUMB_LEN)
                ],
                "{kind:?}: the original, then the thumbnail"
            );
            assert!(
                path.ends_with(&format!(
                    "/send/m.room.message/{}",
                    super::media_transaction_id(room.room_id(), "abc-123")
                )),
                "{path}"
            );
            assert_eq!(content["msgtype"], msgtype);
            assert_eq!(content["url"], "mxc://localhost/original");
            assert_eq!(content["info"]["thumbnail_url"], "mxc://localhost/thumb");
            assert_eq!(
                content["info"]["thumbnail_info"],
                json!({"w": 80, "h": 60, "mimetype": "image/jpeg", "size": THUMB_LEN}),
                "{kind:?}"
            );

            for mode in [ThumbUpload::Reject, ThumbUpload::Slow] {
                seen.lock().unwrap().mode = Some(mode);
                let bounds = super::MediaSendBounds {
                    thumbnail: std::time::Duration::from_millis(200),
                    ..TEST_BOUNDS
                };
                super::send_media_in_room(
                    (&room, uuid::Uuid::nil()),
                    with_thumbnail(kind, content_type).into(),
                    None,
                    None,
                    Relation::default(),
                    None,
                    super::MediaClock::start(bounds),
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("{kind:?} {mode:?}: a thumbnail cannot fail the send: {e:?}")
                });
                let (uploads, path, content) = take(&seen);
                assert_eq!(
                    uploads.len(),
                    2,
                    "{kind:?} {mode:?}: the thumbnail was tried"
                );
                assert!(
                    !path.contains("axon-media-"),
                    "no txn_id, an SDK id: {path}"
                );
                assert_eq!(content["url"], "mxc://localhost/original");
                assert!(
                    content["info"].get("thumbnail_url").is_none()
                        && content["info"].get("thumbnail_file").is_none()
                        && content["info"].get("thumbnail_info").is_none(),
                    "{kind:?} {mode:?}: {content}"
                );
            }
        }

        // A thumbnail URI the homeserver answers with that could not be
        // embedded costs the thumbnail, not the send, on the plain path too.
        seen.lock().unwrap().mode = Some(ThumbUpload::OddUri);
        super::send_media_in_room(
            (&room, uuid::Uuid::nil()),
            with_thumbnail(MediaSendKind::Image, "image/png").into(),
            None,
            None,
            Relation::default(),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .expect("an odd thumbnail URI does not fail the send");
        let (_, _, content) = take(&seen);
        assert!(content["info"].get("thumbnail_url").is_none(), "{content}");

        // `m.audio` has no thumbnail in the spec: none is uploaded.
        seen.lock().unwrap().mode = Some(ThumbUpload::Accept);
        super::send_media_in_room(
            (&room, uuid::Uuid::nil()),
            with_thumbnail(MediaSendKind::Audio, "audio/ogg").into(),
            None,
            None,
            Relation::default(),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .unwrap();
        let (uploads, _, content) = take(&seen);
        assert_eq!(uploads, [("audio/ogg".to_owned(), 3)]);
        assert!(content["info"].get("thumbnail_info").is_none());

        // The preview-aware path attaches it, and uses the txn_id, the same way.
        let message = || axon_core::link_preview::PreviewSend {
            body: "see https://example.org",
            formatted: None,
            relation: Relation::default(),
            previews: vec![axon_core::link_preview::LinkPreview {
                metadata: axon_core::link_preview::PreviewMetadata {
                    matched_url: "https://example.org".into(),
                    ..Default::default()
                },
                image: None,
            }],
        };
        super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            Some(with_thumbnail(MediaSendKind::Video, "video/mp4").into()),
            Some("p-1"),
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .unwrap();
        let (uploads, path, content) = take(&seen);
        assert_eq!(uploads.len(), 2);
        assert!(
            path.ends_with(&format!(
                "/send/m.room.message/{}",
                super::media_transaction_id(room.room_id(), "p-1")
            )),
            "{path}"
        );
        assert_eq!(content["info"]["thumbnail_url"], "mxc://localhost/thumb");
        seen.lock().unwrap().mode = Some(ThumbUpload::Reject);
        super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            Some(with_thumbnail(MediaSendKind::Video, "video/mp4").into()),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .expect("a rejected thumbnail does not fail a preview-aware send");
        let (_, _, content) = take(&seen);
        assert!(content["info"].get("thumbnail_url").is_none(), "{content}");

        // In an encrypted room both uploads are encrypted, and a rejected
        // thumbnail still leaves the original's `file`. Checked at the
        // content step: sending the event would need a real Olm exchange.
        for mode in [ThumbUpload::Accept, ThumbUpload::Reject] {
            seen.lock().unwrap().mode = Some(mode);
            let attachment = with_thumbnail(MediaSendKind::Image, "image/png");
            let mime =
                super::effective_mime(attachment.kind, attachment.content_type.as_deref()).unwrap();
            let clock = super::MediaClock::start(TEST_BOUNDS);
            let (attachment, source) =
                super::upload_original(&room, attachment.into(), &mime, true, &clock)
                    .await
                    .unwrap();
            let info = super::attachment_info(&attachment).unwrap();
            let thumbnail = super::upload_attachment_thumbnail(
                &room,
                attachment.kind,
                attachment.thumbnail,
                true,
                &clock,
            )
            .await;
            let msg_type = super::media_message_type(
                attachment.kind,
                attachment.filename,
                &mime,
                source,
                info,
                None,
                thumbnail,
            );
            let uploads = std::mem::take(&mut seen.lock().unwrap().uploads);
            assert_eq!(
                uploads,
                [
                    ("application/octet-stream".to_owned(), 3),
                    ("application/octet-stream".to_owned(), THUMB_LEN)
                ],
                "{mode:?}: both encrypted"
            );
            let MessageType::Image(image) = msg_type else {
                panic!("an m.image")
            };
            assert!(matches!(image.source, MediaSource::Encrypted(_)));
            let info = image.info.expect("info");
            match mode {
                ThumbUpload::Accept => {
                    assert!(matches!(
                        info.thumbnail_source,
                        Some(MediaSource::Encrypted(_))
                    ));
                    assert!(info.thumbnail_info.is_some());
                }
                _ => assert!(info.thumbnail_source.is_none() && info.thumbnail_info.is_none()),
            }
        }
        server.abort();
    }

    /// ADR 0142 section 8's per-step bounds (issue 1243): with an attachment,
    /// the original's upload, the thumbnail's and the event each run under
    /// their own bound, so a send can take longer than any one of them, and a
    /// slow thumbnail can never time out the send it is optional for. Each
    /// network step still fails when it overruns its own. A text send with
    /// previews has no attachment and keeps one upload budget for everything.
    #[tokio::test]
    async fn each_media_send_step_has_its_own_bound() {
        use std::time::Duration;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(ThumbSeen::default()));
        let (room, server) = preview_test_room(
            axum::Router::new()
                .fallback(thumb_handler)
                .with_state(seen.clone()),
        )
        .await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        // The event's bound is the longer, so a text send that got it (it
        // must not) would be told apart from one that keeps the upload's.
        let bounds = super::MediaSendBounds {
            upload: Duration::from_millis(1000),
            thumbnail: Duration::from_millis(600),
            event: Duration::from_millis(2000),
        };
        let set = |original: u64, send: u64, mode: ThumbUpload| {
            let mut seen = seen.lock().unwrap();
            seen.original_delay = Duration::from_millis(original);
            seen.send_delay = Duration::from_millis(send);
            seen.mode = Some(mode);
            seen.sent.clear();
            seen.uploads.clear();
        };
        let bare = || {
            let mut attachment = with_thumbnail(MediaSendKind::Image, "image/png");
            attachment.thumbnail = None;
            attachment
        };
        let send = |attachment: axon_core::MediaAttachment| {
            super::send_media_in_room(
                (&room, uuid::Uuid::nil()),
                attachment.into(),
                None,
                None,
                Relation::default(),
                None,
                super::MediaClock::start(bounds),
            )
        };

        // 0.8 s original + 0.6 s thumbnail (timed out) + 1.5 s event: 2.9 s
        // in all, longer than any one bound, and each step inside its own.
        set(800, 1500, ThumbUpload::Slow);
        send(with_thumbnail(MediaSendKind::Image, "image/png"))
            .await
            .expect("each step fits its own bound");
        let content = seen.lock().unwrap().sent.pop().expect("sent").1;
        assert!(content["info"].get("thumbnail_url").is_none());

        // An original that overruns the upload bound fails the send.
        set(1300, 0, ThumbUpload::Accept);
        let err = send(bare())
            .await
            .expect_err("the original has its own bound");
        assert!(matches!(err, GatewayError::Timeout(_)), "{err:?}");
        assert!(
            seen.lock().unwrap().sent.is_empty(),
            "no event after a timed-out upload"
        );

        // A quick original leaves nothing over for the event: it gets
        // exactly its own bound, so a 2.5 s event fails.
        set(0, 2500, ThumbUpload::Accept);
        let err = send(bare()).await.expect_err("the event has its own bound");
        assert!(matches!(err, GatewayError::Timeout(_)), "{err:?}");

        // A caption with a preview, sent with the attachment: the same steps.
        let message = || axon_core::link_preview::PreviewSend {
            body: "see https://example.org",
            formatted: None,
            relation: Relation::default(),
            previews: vec![axon_core::link_preview::LinkPreview {
                metadata: axon_core::link_preview::PreviewMetadata {
                    matched_url: "https://example.org".into(),
                    ..Default::default()
                },
                image: None,
            }],
        };
        set(800, 1500, ThumbUpload::Accept);
        super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            Some(bare().into()),
            None,
            super::MediaClock::start(bounds),
        )
        .await
        .expect("a preview send with an attachment has per-step bounds too");

        // A text send with previews: one upload budget for the whole send,
        // so the 1.5 s event that fit an attachment's event bound does not.
        set(0, 800, ThumbUpload::Accept);
        super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            None,
            None,
            super::MediaClock::start(bounds),
        )
        .await
        .expect("a 0.8 s event fits the text send's 1 s budget");
        set(0, 1500, ThumbUpload::Accept);
        let err = super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            None,
            None,
            super::MediaClock::start(bounds),
        )
        .await
        .expect_err("but not a 1.5 s one");
        assert!(matches!(err, GatewayError::Timeout(_)), "{err:?}");
        server.abort();
    }

    /// A caption with a bundled preview image: an attachment whose kind does
    /// not match its type fails before the preview image is uploaded, so a
    /// retry never leaves another orphaned copy on the homeserver. The valid
    /// send first proves the probe sees both uploads when they happen.
    #[tokio::test]
    async fn preview_send_validates_the_attachment_before_any_upload() {
        use axon_core::link_preview::{LinkPreview, PreviewImage, PreviewMetadata, PreviewSend};
        use axum::{
            body::Bytes, extract::State, http::Method, http::StatusCode, response::IntoResponse,
            Json, Router,
        };
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Seen {
            uploads: Vec<String>,
            sent: Vec<serde_json::Value>,
        }
        async fn handler(
            State(seen): State<Arc<Mutex<Seen>>>,
            method: Method,
            uri: axum::http::Uri,
            headers: axum::http::HeaderMap,
            body: Bytes,
        ) -> axum::response::Response {
            let path = uri.path();
            if path.contains("/join") {
                return Json(json!({"room_id":"!preview:localhost"})).into_response();
            }
            if path.ends_with("/media/config") {
                return Json(json!({"m.upload.size": 1024})).into_response();
            }
            if path.contains("/media/") && path.ends_with("/upload") {
                let content_type = headers
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock().unwrap().uploads.push(content_type);
                return Json(json!({"content_uri":"mxc://localhost/uploaded"})).into_response();
            }
            if method == Method::PUT && path.contains("/send/m.room.message/") {
                let content: serde_json::Value = serde_json::from_slice(&body).unwrap();
                seen.lock().unwrap().sent.push(content);
                return Json(json!({"event_id":"$sent:localhost"})).into_response();
            }
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode":"M_NOT_FOUND","error":"absent"})),
            )
                .into_response()
        }

        let seen = Arc::new(Mutex::new(Seen::default()));
        let (room, server) =
            preview_test_room(Router::new().fallback(handler).with_state(seen.clone())).await;
        let message = || PreviewSend {
            body: "clip https://example.org/clip",
            formatted: None,
            relation: Relation::default(),
            previews: vec![LinkPreview {
                metadata: PreviewMetadata {
                    matched_url: "https://example.org/clip".into(),
                    title: Some("Clip".into()),
                    ..Default::default()
                },
                image: Some(PreviewImage {
                    bytes: vec![1, 2, 3],
                    mimetype: "image/png".into(),
                    width: 1,
                    height: 1,
                }),
            }],
        };
        let attachment = |kind, content_type: Option<&str>| axon_core::MediaAttachment {
            kind,
            filename: "clip.mp4".into(),
            content_type: content_type.map(Into::into),
            size_bytes: 3,
            body: axon_core::AttachmentBody::Bytes(vec![4, 5, 6]),
            width: None,
            height: None,
            duration_ms: None,
            thumbnail: None,
        };

        let event_id = super::send_with_previews_in_room(
            &room,
            uuid::Uuid::nil(),
            message(),
            Some(attachment(MediaSendKind::Video, Some("video/mp4")).into()),
            None,
            super::MediaClock::start(TEST_BOUNDS),
        )
        .await
        .expect("a valid send");
        assert_eq!(event_id.response.event_id.as_str(), "$sent:localhost");
        {
            let mut seen = seen.lock().unwrap();
            assert_eq!(seen.uploads.len(), 2, "{:?}", seen.uploads);
            assert!(seen.uploads.contains(&"image/png".to_owned()));
            assert!(seen.uploads.contains(&"video/mp4".to_owned()));
            let sent = seen.sent.pop().expect("one event");
            assert_eq!(sent["msgtype"], "m.video");
            assert_eq!(sent["info"]["mimetype"], "video/mp4");
            seen.uploads.clear();
        }

        for (kind, content_type) in [
            (MediaSendKind::Video, Some("audio/ogg")),
            (MediaSendKind::Audio, None),
            (MediaSendKind::Image, Some("video/mp4")),
        ] {
            let err = super::send_with_previews_in_room(
                &room,
                uuid::Uuid::nil(),
                message(),
                Some(attachment(kind, content_type).into()),
                None,
                super::MediaClock::start(TEST_BOUNDS),
            )
            .await
            .expect_err("a mismatched kind fails");
            assert!(
                matches!(err, GatewayError::Invalid(_)),
                "{kind:?} {content_type:?}: {err:?}"
            );
        }
        let seen = seen.lock().unwrap();
        assert!(seen.uploads.is_empty(), "{:?}", seen.uploads);
        assert!(seen.sent.is_empty());
        drop(seen);
        server.abort();
    }

    #[tokio::test]
    async fn fresh_encryption_rechecks_stale_plaintext_cache_and_never_downgrades_encrypted_rooms()
    {
        use axum::{extract::State, http::StatusCode, response::IntoResponse, Json, Router};
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        };
        use uuid::Uuid;
        let state = Arc::new((
            AtomicUsize::new(0),
            AtomicBool::new(false),
            AtomicBool::new(false),
        ));
        async fn handler(
            State(state): State<Arc<(AtomicUsize, AtomicBool, AtomicBool)>>,
            uri: axum::http::Uri,
        ) -> axum::response::Response {
            if uri.path().contains("/state/m.room.encryption") {
                state.0.fetch_add(1, Ordering::SeqCst);
                if state.2.load(Ordering::SeqCst) {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({"errcode":"M_FORBIDDEN","error":"denied"})),
                    )
                        .into_response();
                }
                if state.1.load(Ordering::SeqCst) {
                    return Json(json!({"algorithm":"m.megolm.v1.aes-sha2"})).into_response();
                }
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"errcode":"M_NOT_FOUND","error":"absent"})),
                )
                    .into_response();
            }
            if uri.path().contains("/join") {
                return Json(json!({"room_id":"!preview:localhost"})).into_response();
            }
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode":"M_NOT_FOUND","error":"absent"})),
            )
                .into_response()
        }
        let (room, server) =
            preview_test_room(Router::new().fallback(handler).with_state(state.clone())).await;
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            info.mark_encryption_state_synced();
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        // The SDK's ordinary "latest" check reuses a cached false value.
        assert!(!room.latest_encryption_state().await.unwrap().is_encrypted());
        assert_eq!(state.0.load(Ordering::SeqCst), 0);
        assert!(!super::fresh_room_encryption(&room, Uuid::nil())
            .await
            .unwrap());
        state.2.store(true, Ordering::SeqCst);
        assert!(super::fresh_room_encryption(&room, Uuid::nil())
            .await
            .is_err());
        state.2.store(false, Ordering::SeqCst);
        state.1.store(true, Ordering::SeqCst);
        assert!(super::fresh_room_encryption(&room, Uuid::nil())
            .await
            .unwrap());
        assert_eq!(state.0.load(Ordering::SeqCst), 3);
        state.1.store(false, Ordering::SeqCst);
        // An older SDK lookup's 404 must preserve positive evidence too.
        room.update_room_info(|mut info| {
            info.set_encryption_event(None);
            (info, matrix_sdk_base::RoomInfoNotableUpdateReasons::empty())
        })
        .await;
        assert!(room.encryption_state().is_encrypted());
        // Once proven encrypted, a missing/redacted/omitted state cannot
        // downgrade the send decision. The retained event is authoritative.
        assert!(super::fresh_room_encryption(&room, Uuid::nil())
            .await
            .unwrap());
        assert_eq!(state.0.load(Ordering::SeqCst), 3);
        server.abort();
    }

    #[test]
    fn replacement_content_edits_plain_text() {
        let json = edit_json(
            json!({ "msgtype": "m.text", "body": "helo" }),
            "hello",
            None,
        );
        assert_eq!(
            json,
            json!({
                "msgtype": "m.text",
                "body": "* hello",
                "m.new_content": { "msgtype": "m.text", "body": "hello" },
                "m.relates_to": { "rel_type": "m.replace", "event_id": EDIT_TARGET },
            })
        );
    }

    #[test]
    fn replacement_content_edits_formatted_text() {
        let json = edit_json(
            json!({ "msgtype": "m.text", "body": "helo" }),
            "**hello**",
            Some(Formatted {
                format: HTML,
                body: "<strong>hello</strong>",
            }),
        );
        assert_eq!(json["m.new_content"]["format"], HTML);
        assert_eq!(
            json["m.new_content"]["formatted_body"],
            "<strong>hello</strong>"
        );
        // The fallback mirrors the formatting with the same `* ` edit prefix.
        assert_eq!(json["body"], "* **hello**");
        assert_eq!(json["formatted_body"], "* <strong>hello</strong>");
    }

    #[test]
    fn replacement_content_keeps_notice_and_emote_msgtypes() {
        for msgtype in ["m.notice", "m.emote"] {
            let json = edit_json(json!({ "msgtype": msgtype, "body": "old" }), "new", None);
            // Axon's store applies only same-msgtype edits; an `m.text`
            // replacement of a notice or emote would be ignored.
            assert_eq!(json["msgtype"], msgtype);
            assert_eq!(json["m.new_content"]["msgtype"], msgtype);
            assert_eq!(json["m.new_content"]["body"], "new");
            assert!(json.get("formatted_body").is_none(), "{json}");
        }
    }

    #[test]
    fn replacement_content_captions_an_uncaptioned_image() {
        // Uncaptioned per MSC2530: no `filename`, so `body` *is* the filename.
        let json = edit_json(
            json!({
                "msgtype": "m.image",
                "body": "IMG_1234.jpg",
                "url": "mxc://example.org/abc",
                "info": { "mimetype": "image/jpeg", "size": 27253, "w": 479, "h": 640 },
            }),
            "my dog",
            None,
        );
        let new = &json["m.new_content"];
        // Issue #401: the replacement stays an image, with the media and info.
        assert_eq!(new["msgtype"], "m.image");
        assert_eq!(new["url"], "mxc://example.org/abc");
        assert_eq!(new["info"]["w"], 479);
        assert_eq!(new["body"], "my dog");
        // The filename moves out of `body`; without this, `my dog` would read
        // as the file's name and no caption would show.
        assert_eq!(new["filename"], "IMG_1234.jpg");
        assert!(new.get("formatted_body").is_none(), "{new}");
        // The fallback is the same image with the `* ` prefix (the
        // matrix-rust-sdk / Element X shape).
        assert_eq!(json["msgtype"], "m.image");
        assert_eq!(json["url"], "mxc://example.org/abc");
        assert_eq!(json["body"], "* my dog");
        assert_eq!(json["m.relates_to"]["rel_type"], "m.replace");
    }

    #[test]
    fn replacement_content_keeps_encrypted_media_and_drops_stale_html() {
        let json = edit_json(
            json!({
                "msgtype": "m.image",
                "body": "old **caption**",
                "format": HTML,
                "formatted_body": "old <strong>caption</strong>",
                "filename": "IMG_1234.jpg",
                "file": encrypted_file(),
                "info": { "mimetype": "image/jpeg" },
            }),
            "plain caption",
            None,
        );
        let new = &json["m.new_content"];
        assert_eq!(new["file"], encrypted_file());
        assert!(new.get("url").is_none(), "{new}");
        assert_eq!(new["filename"], "IMG_1234.jpg");
        assert_eq!(new["body"], "plain caption");
        // A replacement stands in for the whole content: the old caption's
        // HTML must not survive a plain edit, or it would still be rendered.
        assert!(new.get("format").is_none(), "{new}");
        assert!(new.get("formatted_body").is_none(), "{new}");
    }

    #[test]
    fn replacement_content_sets_a_formatted_caption() {
        let json = edit_json(
            json!({
                "msgtype": "m.file",
                "body": "report.pdf",
                "url": "mxc://example.org/pdf",
            }),
            "the **final** report",
            Some(Formatted {
                format: HTML,
                body: "the <strong>final</strong> report",
            }),
        );
        let new = &json["m.new_content"];
        assert_eq!(new["msgtype"], "m.file");
        assert_eq!(new["filename"], "report.pdf");
        assert_eq!(new["format"], HTML);
        assert_eq!(new["formatted_body"], "the <strong>final</strong> report");
    }

    #[test]
    fn replacement_content_removes_a_caption() {
        let captioned = json!({
            "msgtype": "m.video",
            "body": "a caption",
            "format": HTML,
            "formatted_body": "a <em>caption</em>",
            "filename": "clip.mp4",
            "url": "mxc://example.org/clip",
        });
        for removal in ["", "clip.mp4"] {
            let json = edit_json(
                captioned.clone(),
                removal,
                Some(Formatted {
                    format: HTML,
                    body: "<em>ignored</em>",
                }),
            );
            let new = &json["m.new_content"];
            // No caption: `body` is the filename again and `filename` is unset.
            assert_eq!(new["body"], "clip.mp4", "removal {removal:?}");
            assert!(new.get("filename").is_none(), "{new}");
            assert!(new.get("formatted_body").is_none(), "{new}");
            assert_eq!(new["url"], "mxc://example.org/clip");
        }
    }

    #[test]
    fn replacement_content_refuses_unsupported_msgtypes() {
        let err = replacement_content(
            original(json!({
                "msgtype": "m.location",
                "body": "Big Ben",
                "geo_uri": "geo:51.5008,0.1247",
            })),
            EDIT_TARGET.try_into().expect("valid event id"),
            "somewhere else",
            None,
        )
        .expect_err("a location is not editable");
        assert!(
            matches!(&err, GatewayError::Invalid(message) if message.contains("m.location")),
            "{err:?}"
        );
    }

    fn raw_event(event: serde_json::Value) -> Raw<AnySyncTimelineEvent> {
        serde_json::from_value(event).expect("raw event")
    }

    #[test]
    fn editable_message_content_accepts_a_room_message() {
        let content = editable_message_content(&raw_event(json!({
            "type": "m.room.message",
            "event_id": EDIT_TARGET,
            "sender": "@me:example.org",
            "origin_server_ts": 1,
            "content": { "msgtype": "m.image", "body": "a.png", "url": "mxc://example.org/a" },
        })))
        .expect("editable");
        assert_eq!(content.msgtype.msgtype(), "m.image");
    }

    #[test]
    fn editable_message_content_refuses_undecryptable_redacted_and_other_events() {
        let undecryptable = raw_event(json!({
            "type": "m.room.encrypted",
            "event_id": EDIT_TARGET,
            "sender": "@me:example.org",
            "origin_server_ts": 1,
            "content": {
                "algorithm": "m.megolm.v1.aes-sha2",
                "ciphertext": "AwgAEnAC",
                "device_id": "DEVICE",
                "sender_key": "sender+key",
                "session_id": "session",
            },
        }));
        let redacted = raw_event(json!({
            "type": "m.room.message",
            "event_id": EDIT_TARGET,
            "sender": "@me:example.org",
            "origin_server_ts": 1,
            "content": {},
            "unsigned": {
                "redacted_because": {
                    "type": "m.room.redaction",
                    "event_id": "$redaction:example.org",
                    "sender": "@me:example.org",
                    "origin_server_ts": 2,
                    "redacts": EDIT_TARGET,
                    "content": { "redacts": EDIT_TARGET },
                },
            },
        }));
        let reaction = raw_event(json!({
            "type": "m.reaction",
            "event_id": EDIT_TARGET,
            "sender": "@me:example.org",
            "origin_server_ts": 1,
            "content": {
                "m.relates_to": {
                    "rel_type": "m.annotation",
                    "event_id": "$other:example.org",
                    "key": "👍",
                },
            },
        }));
        for (raw, expected) in [
            (undecryptable, "could not be decrypted"),
            (redacted, "redacted"),
            (reaction, "m.reaction"),
        ] {
            let err = editable_message_content(&raw).expect_err("not editable");
            assert!(
                matches!(&err, GatewayError::Invalid(message) if message.contains(expected)),
                "expected {expected:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn sticker_content_retains_metadata_and_thread_semantics() {
        let sticker = axon_core::image_pack::Sticker {
            body: "A wave".into(),
            url: "mxc://example.org/wave".into(),
            info: json!({"w":256,"h":128,"mimetype":"image/png","is_animated":false}),
        };
        let content = sticker_content(
            &sticker,
            Relation {
                reply_to: None,
                thread_root: Some("$root"),
            },
        )
        .unwrap();
        assert_eq!(content["url"], sticker.url);
        assert_eq!(content["info"], sticker.info);
        assert_eq!(
            content["m.relates_to"],
            json!({"rel_type":"m.thread","event_id":"$root"})
        );
        assert!(content.get("msgtype").is_none());
        assert!(sticker_content(
            &sticker,
            Relation {
                reply_to: None,
                thread_root: Some("bad")
            }
        )
        .is_err());
    }

    #[test]
    fn message_relates_to_maps_thread_member_without_reply() {
        let relates_to = message_relates_to(Relation {
            reply_to: None,
            thread_root: Some(THREAD_ROOT),
        })
        .expect("valid relation")
        .expect("thread relation");

        assert_eq!(
            relates_to,
            json!({
                "rel_type": "m.thread",
                "event_id": THREAD_ROOT,
            })
        );
    }

    #[test]
    fn message_relates_to_maps_thread_reply() {
        let relates_to = message_relates_to(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: Some(THREAD_ROOT),
        })
        .expect("valid relation")
        .expect("thread reply relation");

        assert_eq!(
            relates_to,
            json!({
                "rel_type": "m.thread",
                "event_id": THREAD_ROOT,
                "m.in_reply_to": {
                    "event_id": REPLY_EVENT,
                },
            })
        );
    }

    #[test]
    fn message_relates_to_maps_plain_reply() {
        let relates_to = message_relates_to(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: None,
        })
        .expect("valid relation")
        .expect("reply relation");

        assert_eq!(
            relates_to,
            json!({ "m.in_reply_to": { "event_id": REPLY_EVENT } })
        );
    }

    #[test]
    fn message_relates_to_rejects_invalid_event_ids() {
        let bad_reply = message_relates_to(Relation {
            reply_to: Some("not-an-event-id"),
            thread_root: None,
        })
        .expect_err("bad reply id should fail");
        assert!(
            matches!(bad_reply, GatewayError::Invalid(message) if message.starts_with("reply_to:"))
        );

        let bad_thread = message_relates_to(Relation {
            reply_to: None,
            thread_root: Some("not-an-event-id"),
        })
        .expect_err("bad thread id should fail");
        assert!(
            matches!(bad_thread, GatewayError::Invalid(message) if message.starts_with("thread_root:"))
        );
    }

    #[test]
    fn attachment_reply_returns_none_without_relation() {
        assert!(attachment_reply(Relation::default())
            .expect("unrelated attachment")
            .is_none());
    }

    #[test]
    fn attachment_reply_maps_plain_reply() {
        let reply = attachment_reply(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: None,
        })
        .expect("plain reply")
        .expect("reply metadata");

        assert_eq!(reply.event_id.as_str(), REPLY_EVENT);
        assert_eq!(reply.enforce_thread, EnforceThread::Unthreaded);
        assert_eq!(reply.add_mentions, AddMentions::Yes);
    }

    #[test]
    fn attachment_reply_returns_none_for_thread_member_only() {
        // thread_root without reply_to is the "thread member, not a reply"
        // shape (#266) — that's `thread_member_root`'s job, not this
        // function's, precisely because this function has no way to express
        // it without a fallback `m.in_reply_to`.
        assert!(attachment_reply(Relation {
            reply_to: None,
            thread_root: Some(THREAD_ROOT),
        })
        .expect("thread_root-only is not an error")
        .is_none());
    }

    #[test]
    fn attachment_reply_maps_thread_with_explicit_reply() {
        let reply = attachment_reply(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: Some(THREAD_ROOT),
        })
        .expect("thread reply relation")
        .expect("reply metadata");

        assert_eq!(reply.event_id.as_str(), REPLY_EVENT);
        assert_eq!(
            reply.enforce_thread,
            EnforceThread::Threaded(ReplyWithinThread::Yes)
        );
        assert_eq!(reply.add_mentions, AddMentions::Yes);
    }

    #[test]
    fn attachment_reply_rejects_invalid_event_ids() {
        let bad_reply = attachment_reply(Relation {
            reply_to: Some("not-an-event-id"),
            thread_root: None,
        })
        .expect_err("bad reply id should fail");
        assert!(
            matches!(bad_reply, GatewayError::Invalid(message) if message.starts_with("reply_to:"))
        );

        let bad_thread = attachment_reply(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: Some("not-an-event-id"),
        })
        .expect_err("bad thread id should fail");
        assert!(
            matches!(bad_thread, GatewayError::Invalid(message) if message.starts_with("thread_root:"))
        );
    }

    #[test]
    fn thread_member_root_returns_none_without_thread_root() {
        assert!(thread_member_root(Relation::default())
            .expect("unrelated attachment")
            .is_none());
        assert!(thread_member_root(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: None,
        })
        .expect("plain reply")
        .is_none());
    }

    #[test]
    fn thread_member_root_returns_none_when_reply_to_is_also_set() {
        // thread_root + reply_to is an explicit in-thread reply, which
        // `attachment_reply` already handles correctly — not this function's
        // job.
        assert!(thread_member_root(Relation {
            reply_to: Some(REPLY_EVENT),
            thread_root: Some(THREAD_ROOT),
        })
        .expect("thread reply")
        .is_none());
    }

    #[test]
    fn thread_member_root_parses_thread_root_only() {
        let root = thread_member_root(Relation {
            reply_to: None,
            thread_root: Some(THREAD_ROOT),
        })
        .expect("thread member")
        .expect("thread root present");
        assert_eq!(root.as_str(), THREAD_ROOT);
    }

    #[test]
    fn thread_member_root_rejects_invalid_event_id() {
        let err = thread_member_root(Relation {
            reply_to: None,
            thread_root: Some("not-an-event-id"),
        })
        .expect_err("bad thread id should fail");
        assert!(
            matches!(err, GatewayError::Invalid(message) if message.starts_with("thread_root:"))
        );
    }

    #[test]
    fn merge_power_level_changes_applies_role_thresholds() {
        let mut power_levels = default_power_levels();
        let changes = PowerLevelChanges {
            ban: Some(80),
            state_default: Some(60),
            ..Default::default()
        };
        merge_power_level_changes(&mut power_levels, &changes).expect("valid change");
        assert_eq!(power_levels.ban, Int::from(80));
        assert_eq!(power_levels.state_default, Int::from(60));
        // Untouched fields keep their spec default.
        assert_eq!(power_levels.kick, Int::from(50));
        assert_eq!(power_levels.users_default, Int::from(0));
    }

    #[test]
    fn merge_power_level_changes_merges_user_levels_without_clobbering_others() {
        let mut power_levels = default_power_levels();
        let alice = UserId::parse("@alice:example.org").unwrap();
        power_levels.users.insert(alice.clone(), 50.into());

        let mut users = std::collections::HashMap::new();
        users.insert("@bob:example.org".to_owned(), 75);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        merge_power_level_changes(&mut power_levels, &changes).expect("valid change");

        assert_eq!(power_levels.users.get(&alice).copied(), Some(50.into()));
        let bob = UserId::parse("@bob:example.org").unwrap();
        assert_eq!(power_levels.users.get(&bob).copied(), Some(75.into()));
    }

    #[test]
    fn merge_power_level_changes_removes_a_user_entry_set_back_to_the_default() {
        let mut power_levels = default_power_levels();
        let bob = UserId::parse("@bob:example.org").unwrap();
        power_levels.users.insert(bob.clone(), 50.into());

        let mut users = std::collections::HashMap::new();
        users.insert("@bob:example.org".to_owned(), 0); // users_default is 0
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        merge_power_level_changes(&mut power_levels, &changes).expect("valid change");

        assert!(
            !power_levels.users.contains_key(&bob),
            "a level equal to users_default should be removed, not written as an explicit override"
        );
    }

    #[test]
    fn merge_power_level_changes_rejects_a_malformed_user_id() {
        let mut power_levels = default_power_levels();
        let mut users = std::collections::HashMap::new();
        users.insert("not-a-user-id".to_owned(), 50);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        let err = merge_power_level_changes(&mut power_levels, &changes).expect_err("bad user id");
        assert!(matches!(err, GatewayError::Invalid(message) if message.starts_with("user id:")));
    }

    #[test]
    fn check_self_demotion_guardrail_allows_a_no_op_when_caller_already_lacks_permission() {
        let before = default_power_levels();
        let own_user_id = UserId::parse("@alice:example.org").unwrap();
        // Caller is already at the default (0), below state_default (50) —
        // nothing about this request caused that (it's a no-op), so the
        // guardrail must not block it: doing so would misleadingly imply
        // acknowledge_self_demotion could rescue a caller the homeserver is
        // going to reject with 403 regardless.
        let merged = before.clone();

        check_self_demotion_guardrail(&before, &merged, &own_user_id, false)
            .expect("a request that doesn't itself strand the caller must not be blocked");
    }

    #[test]
    fn check_self_demotion_guardrail_blocks_a_change_that_causes_a_self_lockout() {
        let mut before = default_power_levels();
        let own_user_id = UserId::parse("@alice:example.org").unwrap();
        // Caller currently holds an explicit level (100) at/above
        // state_default (50), so they can self-correct today.
        before.users.insert(own_user_id.clone(), 100.into());

        let mut merged = before.clone();
        let mut users = std::collections::HashMap::new();
        users.insert(own_user_id.to_string(), 10);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        merge_power_level_changes(&mut merged, &changes).unwrap();

        let err = check_self_demotion_guardrail(&before, &merged, &own_user_id, false).expect_err(
            "this request itself drops the caller below what's required to self-correct",
        );
        assert!(matches!(err, GatewayError::Invalid(_)));
    }

    #[test]
    fn check_self_demotion_guardrail_allows_the_bypass_flag() {
        let mut before = default_power_levels();
        let own_user_id = UserId::parse("@alice:example.org").unwrap();
        before.users.insert(own_user_id.clone(), 100.into());
        let mut merged = before.clone();
        let mut users = std::collections::HashMap::new();
        users.insert(own_user_id.to_string(), 10);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        merge_power_level_changes(&mut merged, &changes).unwrap();

        check_self_demotion_guardrail(&before, &merged, &own_user_id, true)
            .expect("acknowledge_self_demotion bypasses the guardrail");
    }

    #[test]
    fn check_self_demotion_guardrail_allows_a_change_that_keeps_caller_at_required_level() {
        let mut before = default_power_levels();
        let own_user_id = UserId::parse("@alice:example.org").unwrap();
        before.users.insert(own_user_id.clone(), 100.into());
        let mut merged = before.clone();
        let mut users = std::collections::HashMap::new();
        users.insert(own_user_id.to_string(), 100);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };
        merge_power_level_changes(&mut merged, &changes).unwrap();

        check_self_demotion_guardrail(&before, &merged, &own_user_id, false)
            .expect("caller's own level (100) stays at/above state_default (50)");
    }

    /// Room id for the resolution tests' log fields; they read no room.
    const ROOM: &str = "!room:example.org";

    /// A room-version-12 [`RoomPowerLevels`] whose creators are privileged:
    /// they hold an infinite level and must not appear in `users` (issue 324).
    fn v12_power_levels(creators: &[&str]) -> RoomPowerLevels {
        let rules = RoomVersionId::V12
            .rules()
            .expect("V12 has rules")
            .authorization;
        let creators: Vec<_> = creators
            .iter()
            .map(|user_id| UserId::parse(*user_id).unwrap())
            .collect();
        RoomPowerLevels::new(RoomPowerLevelsSource::None, &rules, creators)
    }

    #[test]
    fn resolve_power_levels_reads_a_v12_creator_as_infinite() {
        let power_levels = v12_power_levels(&["@zed:example.org", "@alice:example.org"]);
        let alice = UserId::parse("@alice:example.org").unwrap();

        let resolved = resolve_power_levels(power_levels, &alice, uuid::Uuid::nil(), ROOM);

        assert_eq!(resolved.own_level, ResolvedUserLevel::Infinite);
        assert_eq!(
            resolved.for_user("@zed:example.org"),
            ResolvedUserLevel::Infinite
        );
        assert_eq!(
            resolved.for_user("@bob:example.org"),
            ResolvedUserLevel::Int(0)
        );
        assert_eq!(
            resolved.privileged_creators,
            vec!["@alice:example.org", "@zed:example.org"],
            "creators are listed, sorted, though `users` cannot name them"
        );
        assert!(resolved.users.is_empty());
    }

    #[test]
    fn resolve_power_levels_reads_a_v12_non_creator_from_users_or_the_default() {
        let mut power_levels = v12_power_levels(&["@alice:example.org"]);
        let bob = UserId::parse("@bob:example.org").unwrap();
        let carol = UserId::parse("@carol:example.org").unwrap();
        power_levels.users.insert(bob.clone(), 50.into());

        assert_eq!(
            resolve_power_levels(power_levels.clone(), &bob, uuid::Uuid::nil(), ROOM).own_level,
            ResolvedUserLevel::Int(50)
        );
        assert_eq!(
            resolve_power_levels(power_levels, &carol, uuid::Uuid::nil(), ROOM).own_level,
            ResolvedUserLevel::Int(0)
        );
    }

    #[test]
    fn resolve_power_levels_lists_no_privileged_creators_before_v12() {
        let rules = RoomVersionId::V11
            .rules()
            .expect("V11 has rules")
            .authorization;
        let alice = UserId::parse("@alice:example.org").unwrap();
        // Before v12 the creator is an ordinary `users` entry at 100.
        let power_levels =
            RoomPowerLevels::new(RoomPowerLevelsSource::None, &rules, [alice.clone()]);

        let resolved = resolve_power_levels(power_levels, &alice, uuid::Uuid::nil(), ROOM);

        assert_eq!(resolved.own_level, ResolvedUserLevel::Int(100));
        assert_eq!(resolved.for_user(alice.as_str()), resolved.own_level);
        assert!(resolved.privileged_creators.is_empty());
        assert_eq!(resolved.users.get("@alice:example.org"), Some(&100));
    }

    #[test]
    fn merge_refuses_a_level_for_a_v12_creator_and_names_them() {
        // Issue 324 asked whether a v12 creator, who cannot be written into
        // `users`, is handled. Any level for a creator is refused before the
        // guardrail or a send, including one equal to `users_default`, which
        // would otherwise be merged away and report success with no change.
        for requested in [10, 0] {
            let mut power_levels = v12_power_levels(&["@alice:example.org"]);
            let mut users = std::collections::HashMap::new();
            users.insert("@alice:example.org".to_owned(), requested);
            let changes = PowerLevelChanges {
                users,
                ..Default::default()
            };

            let err = merge_power_level_changes(&mut power_levels, &changes)
                .expect_err("a creator's level cannot be set");

            assert!(
                matches!(
                    &err,
                    GatewayError::Invalid(message)
                        if message.starts_with("@alice:example.org is a creator of this room")
                ),
                "requested {requested}: {err:?}"
            );
            assert!(power_levels.users.is_empty(), "nothing was merged");
        }
    }

    #[test]
    fn a_v12_creator_passes_the_guardrail_whatever_the_thresholds() {
        // A creator stays infinite, so raising the threshold for
        // m.room.power_levels cannot strand them.
        let before = v12_power_levels(&["@alice:example.org"]);
        let alice = UserId::parse("@alice:example.org").unwrap();
        let mut merged = before.clone();
        let changes = PowerLevelChanges {
            state_default: Some(1_000_000),
            ..Default::default()
        };
        merge_power_level_changes(&mut merged, &changes).unwrap();

        check_self_demotion_guardrail(&before, &merged, &alice, false)
            .expect("a creator's level stays infinite, so nothing strands them");
    }

    #[test]
    fn merge_still_accepts_a_level_for_a_v12_non_creator() {
        let mut power_levels = v12_power_levels(&["@alice:example.org"]);
        let mut users = std::collections::HashMap::new();
        users.insert("@bob:example.org".to_owned(), 50);
        let changes = PowerLevelChanges {
            users,
            ..Default::default()
        };

        merge_power_level_changes(&mut power_levels, &changes).unwrap();

        let bob = UserId::parse("@bob:example.org").unwrap();
        assert_eq!(power_levels.users.get(&bob), Some(&50.into()));
        RoomPowerLevelsEventContent::try_from(power_levels)
            .expect("a non-creator entry is a valid v12 power-levels event");
    }

    /// The `matrix_sdk::Error` a homeserver answering `status` with `body`
    /// produces, so [`denies_knowing_room`] is exercised over its real
    /// extraction path — `Error` → `HttpError::Api` → the ruma client-API
    /// error, then status *and* errcode off that — rather than only through
    /// [`is_room_gone_answer`], which is handed both values already unpacked.
    fn sdk_error(status: u16, body: ErrorBody) -> matrix_sdk::Error {
        let status = HttpStatus::from_u16(status).expect("valid status code");
        HttpError::Api(Box::new(FromHttpResponseError::Server(
            RumaApiError::MatrixError(MatrixApiError::new(status, body)),
        )))
        .into()
    }

    /// The `errcode` + `error` shape a Matrix endpoint answers with.
    fn matrix_body(kind: ErrorKind, message: &str) -> ErrorBody {
        ErrorBody::Standard(StandardErrorBody::new(kind, message.to_owned()))
    }

    /// Both of Synapse's real answers for a room it has purged, verbatim.
    #[test]
    fn a_404_denying_the_room_is_evidence() {
        assert!(denies_knowing_room(&sdk_error(
            404,
            matrix_body(ErrorKind::Unknown, "Not a known room")
        )));
        assert!(denies_knowing_room(&sdk_error(
            404,
            matrix_body(
                ErrorKind::Unknown,
                "Can't join remote room because no servers that are in the room have been provided."
            )
        )));
        assert!(denies_knowing_room(&sdk_error(
            404,
            matrix_body(ErrorKind::NotFound, "Room not found")
        )));
    }

    /// The guardrail, at the level that actually runs in production: nothing
    /// but a `404` denying the room may reach [`LeaveOutcome::Gone`] and delete
    /// a user's pending invite.
    #[test]
    fn nothing_but_a_404_denying_the_room_is_evidence() {
        // A server ACL and "not in that room" are indistinguishable, at any
        // status — this is the case ADR 0091 refused to act on and ADR 0094
        // still refuses.
        assert!(!denies_knowing_room(&sdk_error(
            403,
            matrix_body(ErrorKind::Forbidden, "You are not invited to this room.")
        )));
        assert!(!denies_knowing_room(&sdk_error(
            404,
            matrix_body(ErrorKind::Forbidden, "banned by server ACL")
        )));
        // `M_UNKNOWN` is Matrix's catch-all; off a 404 it says nothing about
        // whether the room exists.
        assert!(!denies_knowing_room(&sdk_error(
            500,
            matrix_body(ErrorKind::Unknown, "Internal server error")
        )));
        assert!(!denies_knowing_room(&sdk_error(
            502,
            matrix_body(ErrorKind::Unknown, "bad gateway")
        )));
        // A 404 whose body is not the `errcode` shape carries no errcode at
        // all — a reverse proxy answering for the homeserver, say.
        assert!(!denies_knowing_room(&sdk_error(
            404,
            ErrorBody::Json(json!({ "nginx": "not found" }))
        )));
    }
}

/// End-to-end coverage for the [`denies_knowing_room`] *callers* (ADR 0094):
/// a real [`SdkGateway`] against a stand-in homeserver, so the classification,
/// the outcome it produces, and the dead-room record it leaves behind are all
/// exercised through [`SdkGateway::leave`] itself rather than stubbed.
#[cfg(test)]
mod disowned_room_tests {
    use std::net::SocketAddr;

    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::ruma::OwnedRoomId;
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{SessionMeta, SessionTokens};
    use serde_json::json;
    use tokio::sync::broadcast;
    use uuid::Uuid;

    use super::*;

    /// Serve `router` on an ephemeral loopback port, mirroring `discovery.rs`'s
    /// and `engine.rs`'s harnesses.
    pub(super) async fn serve(router: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    }

    /// A homeserver that answers `status` + `body` to a leave.
    fn leave_router(status: StatusCode, body: serde_json::Value) -> Router {
        Router::new().route(
            "/_matrix/client/v3/rooms/{room_id}/leave",
            post(move || {
                let body = body.clone();
                async move { (status, Json(body)) }
            }),
        )
    }

    /// A gateway whose client points at `addr`.
    ///
    /// The session restore is load-bearing rather than ceremony: leave requires
    /// authentication, so an anonymous client fails locally with "no access
    /// token provided" and never opens a connection — an error that carries no
    /// status, and so would classify as a plain failure no matter what the
    /// stand-in homeserver was configured to say.
    ///
    /// The client is injected rather than connected, so no account row, no
    /// login and no SDK store directory are involved. It knows no rooms, which
    /// is exactly the production shape here: Sliding Sync had evicted these
    /// rooms from the SDK's map, so `leave` takes the raw client-server
    /// fallback.
    pub(super) async fn gateway_for(
        addr: SocketAddr,
        account_id: Uuid,
    ) -> (SdkGateway, ClientManager) {
        // Without retry disabled the SDK retries a 5xx for the whole default
        // retry window, so the tests below that answer 5xx would spend it
        // before asserting anything.
        gateway_with(
            addr,
            account_id,
            matrix_sdk::config::RequestConfig::new().disable_retry(),
        )
        .await
    }

    /// [`gateway_for`] with the client's request config spelled out.
    async fn gateway_with(
        addr: SocketAddr,
        account_id: Uuid,
        request_config: matrix_sdk::config::RequestConfig,
    ) -> (SdkGateway, ClientManager) {
        gateway_around(restored_client(addr, request_config).await, account_id).await
    }

    /// A gateway whose account uses `client`.
    pub(super) async fn gateway_around(
        client: Client,
        account_id: Uuid,
    ) -> (SdkGateway, ClientManager) {
        gateway_configured(client, account_id, axon_core::SyncConfig::default()).await
    }

    /// [`gateway_around`] with the sync config spelled out.
    async fn gateway_configured(
        client: Client,
        account_id: Uuid,
        config: axon_core::SyncConfig,
    ) -> (SdkGateway, ClientManager) {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        let manager = ClientManager::new(store.clone(), config);
        manager.inject_for_test(account_id, client).await;

        let (live_tx, _rx) = broadcast::channel(16);
        (SdkGateway::new(manager.clone(), store, live_tx), manager)
    }

    /// A client against `addr` with a restored session, always the same
    /// device.
    async fn restored_client(
        addr: SocketAddr,
        request_config: matrix_sdk::config::RequestConfig,
    ) -> Client {
        let client = Client::builder()
            .homeserver_url(format!("http://{addr}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .request_config(request_config)
            .build()
            .await
            .expect("client against the stand-in homeserver");
        restore_session(&client).await;
        client
    }

    pub(super) async fn restore_session(client: &Client) {
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SessionMeta {
                        user_id: matrix_sdk::ruma::UserId::parse("@leaver:localhost")
                            .expect("test user id"),
                        device_id: "LEAVEDEV".into(),
                    },
                    tokens: SessionTokens {
                        access_token: "leave-token".to_owned(),
                        refresh_token: None,
                    },
                },
                RoomLoadSettings::default(),
            )
            .await
            .expect("restore a session so the leave is actually sent");
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn cached_power_levels_do_not_wait_for_a_busy_client() {
        let account_id = Uuid::new_v4();
        let (gateway, manager) = gateway_for(serve(Router::new()).await, account_id).await;
        let _guard = manager.lock_client_requests(account_id).await;
        let levels = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            gateway.cached_power_levels(account_id, "!r:localhost"),
        )
        .await
        .expect("a member page must not wait on account lifecycle work");
        assert!(levels.is_none());
    }

    /// Review of #1210 and #1292: a profile avatar uploads outside the media
    /// send, and its refusal is recorded even before the account was ever
    /// read. Here the SDK refuses against the `m.upload.size` it cached (2
    /// bytes), which caps what the account advertises. The cap belongs to that
    /// client: a rebuilt one restoring the same device starts clean, even
    /// after a read through the old client re-created its entry.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_avatar_refused_as_too_large_caps_the_limit_for_that_client_only() {
        use crate::upload_limits::Read;
        use tokio::time::Instant;

        let account_id = Uuid::new_v4();
        let router = Router::new().route(
            "/_matrix/client/v1/media/config",
            axum::routing::get(|| async { Json(json!({"m.upload.size": 2})) }),
        );
        let addr = serve(router).await;
        let (gateway, manager) = gateway_for(addr, account_id).await;
        let cache = manager.upload_limit_cache();
        let old = manager.cached(account_id).expect("injected client");

        let error = gateway
            .set_account_avatar(
                account_id,
                axon_core::MediaAttachment {
                    kind: MediaSendKind::Image,
                    filename: "avatar.png".into(),
                    content_type: Some("image/png".into()),
                    size_bytes: 3,
                    body: axon_core::AttachmentBody::Bytes(b"abc".to_vec()),
                    width: None,
                    height: None,
                    duration_ms: None,
                    thumbnail: None,
                },
            )
            .await
            .expect_err("the upload is refused");
        assert!(
            matches!(error, GatewayError::UploadTooLarge(_)),
            "{error:?}"
        );
        assert_eq!(
            cache.read(account_id, old.generation(), Instant::now()),
            Read {
                max_bytes: Some(2),
                start_refresh: true
            },
            "the refusal before any read is kept"
        );

        // Logout takes the client; a read through the old lease re-creates
        // its entry. A rebuilt client with the same device does not inherit it.
        let old_generation = old.generation();
        drop(old);
        drop(manager.take(account_id).await);
        cache.read(account_id, old_generation, Instant::now());
        manager
            .inject_for_test(
                account_id,
                restored_client(
                    addr,
                    matrix_sdk::config::RequestConfig::new().disable_retry(),
                )
                .await,
            )
            .await;
        let new = manager.cached(account_id).expect("rebuilt client");
        assert!(new.generation() > old_generation);
        assert_eq!(
            cache.read(account_id, new.generation(), Instant::now()),
            Read {
                max_bytes: None,
                start_refresh: true
            }
        );
    }

    const DEAD_ROOM: &str = "!disowned:localhost";

    fn dead_room_id() -> OwnedRoomId {
        RoomId::parse(DEAD_ROOM).expect("test room id")
    }

    /// The production case (ADR 0094): Synapse answers a reject with
    /// `404 M_UNKNOWN`, and that must come back as `Gone` — a `200` to the
    /// user, and a record the invite watcher can act on. Before this change
    /// the same answer was a `502` and the invite was unclearable by any
    /// route the API exposes.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_404_denying_the_room_leaves_it_gone() {
        let account_id = Uuid::new_v4();
        let addr = serve(leave_router(
            StatusCode::NOT_FOUND,
            json!({ "errcode": "M_UNKNOWN", "error": "Not a known room" }),
        ))
        .await;
        let (gateway, manager) = gateway_for(addr, account_id).await;

        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Ok(LeaveOutcome::Gone)),
            "a homeserver denying the room is evidence the membership is gone, got {outcome:?}"
        );
        assert!(
            manager.is_room_dead(account_id, &dead_room_id()),
            "`Gone` must record the room too, or the invite watcher re-persists the \
             row on its next sweep and undoes the reject"
        );
    }

    /// `M_FORBIDDEN` stays [`LeaveOutcome::Unconfirmed`]: with no local `Room`
    /// to corroborate against, a server ACL and "not in that room" look the
    /// same, so the row survives. This is the guardrail that keeps a
    /// misbehaving ACL from silently destroying a live invite.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_forbidden_leave_is_unconfirmed_and_records_nothing() {
        let account_id = Uuid::new_v4();
        let addr = serve(leave_router(
            StatusCode::FORBIDDEN,
            json!({ "errcode": "M_FORBIDDEN", "error": "You are not in that room" }),
        ))
        .await;
        let (gateway, manager) = gateway_for(addr, account_id).await;

        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Ok(LeaveOutcome::Unconfirmed)),
            "M_FORBIDDEN is not evidence about the room, got {outcome:?}"
        );
        assert!(
            !manager.is_room_dead(account_id, &dead_room_id()),
            "an unconfirmed leave must not mark the room dead"
        );
    }

    /// The status half of the pair, isolated. A `502 M_UNKNOWN` carries the
    /// *same errcode* as the production case and differs only in status, so a
    /// classifier keyed on the errcode alone would read an upstream outage as
    /// proof the room is gone and delete the user's invite. It must stay
    /// [`LeaveOutcome::Unconfirmed`] (ADR 0091's behaviour, unchanged) and
    /// leave no dead-room record behind.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_same_errcode_off_a_404_is_not_evidence() {
        let account_id = Uuid::new_v4();
        let addr = serve(leave_router(
            StatusCode::BAD_GATEWAY,
            json!({ "errcode": "M_UNKNOWN", "error": "bad gateway" }),
        ))
        .await;
        let (gateway, manager) = gateway_for(addr, account_id).await;

        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Ok(LeaveOutcome::Unconfirmed)),
            "M_UNKNOWN off a 404 says nothing about the room, got {outcome:?}"
        );
        assert!(
            !manager.is_room_dead(account_id, &dead_room_id()),
            "an outage must not mark the room dead"
        );
    }

    /// A homeserver that never answers within the SDK's own request timeout
    /// (30 s by default, shortened here). That timeout fires before the
    /// adapter's outer deadline whenever the deadline is longer, so it must be
    /// a timeout too, not an upstream failure: Synapse may still complete the
    /// leave (ADR 0121 decision 5). It used to fall through to `Upstream`, a
    /// `502`, since a timeout carries no errcode.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_leave_the_sdk_gives_up_on_is_a_timeout() {
        let account_id = Uuid::new_v4();
        let addr = serve(Router::new().route(
            "/_matrix/client/v3/rooms/{room_id}/leave",
            post(|| async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                StatusCode::OK
            }),
        ))
        .await;
        let (gateway, manager) = gateway_with(
            addr,
            account_id,
            matrix_sdk::config::RequestConfig::new()
                .disable_retry()
                .timeout(std::time::Duration::from_millis(200)),
        )
        .await;

        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Err(GatewayError::Timeout(_))),
            "a homeserver that never answered gave no verdict, got {outcome:?}"
        );
        assert!(
            !manager.is_room_dead(account_id, &dead_room_id()),
            "a timeout must not mark the room dead"
        );
    }

    /// What the stand-in homeserver says this account's membership is.
    fn own_membership(membership: &str) -> serde_json::Value {
        json!({
            "type": "m.room.member",
            "room_id": DEAD_ROOM,
            "state_key": "@leaver:localhost",
            "sender": "@leaver:localhost",
            "event_id": "$current",
            "origin_server_ts": 2_000,
            "content": { "membership": membership },
        })
    }

    /// What [`leave_unknown_room`] left behind.
    #[derive(Debug, PartialEq)]
    struct AfterLeave {
        /// `None` if the membership could not be read.
        record: Option<DepartureRecord>,
        listed: bool,
        /// The stored membership's event ID.
        stored: String,
        /// Whether the room's history is still there after a purge pass.
        history: bool,
        /// What clients were told to re-read.
        invalidated: Vec<RoomDetailSource>,
    }

    impl AfterLeave {
        fn unlisted() -> Self {
            AfterLeave {
                record: Some(DepartureRecord::Stored),
                listed: false,
                stored: "$current".to_owned(),
                history: true,
                invalidated: vec![RoomDetailSource::SpaceGraph, RoomDetailSource::Members],
            }
        }

        fn untouched(record: Option<DepartureRecord>) -> Self {
            AfterLeave {
                record,
                listed: true,
                stored: "$joined".to_owned(),
                history: true,
                invalidated: Vec::new(),
            }
        }
    }

    /// Leave a room Axon lists as joined but the SDK does not know, then record
    /// the departure as the API adapter does. The homeserver accepts the leave
    /// and answers `state` to the membership read.
    async fn leave_unknown_room(
        state: (StatusCode, serde_json::Value),
        purge_on_leave: bool,
    ) -> AfterLeave {
        let router = leave_router(StatusCode::OK, json!({})).route(
            "/_matrix/client/v3/rooms/{room_id}/state/{event_type}/{state_key}",
            axum::routing::get(
                move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
                    let (status, body) = state.clone();
                    async move {
                        assert_eq!(query.as_deref(), Some("format=event"));
                        (status, Json(body))
                    }
                },
            ),
        );
        let addr = serve(router).await;
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        // The harness always signs in as `@leaver`; the port keeps the row
        // apart from other tests' accounts.
        let account_id = store
            .upsert_account("@leaver:localhost", &format!("http://{addr}"))
            .await
            .expect("account")
            .account_id;
        let joined = json!({ "membership": "join" });
        store
            .upsert_event(&axon_store::NewEvent {
                event_id: "$joined",
                room_id: DEAD_ROOM,
                account_id,
                sender: "@leaver:localhost",
                origin_ts: 1_000,
                event_type: "m.room.member",
                content: Some(joined.clone()),
                raw_event: json!({ "content": joined.clone() }),
                megolm_session_id: None,
                redacts: None,
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .expect("event");
        store
            .upsert_room_state_for_local_user(
                &RoomStateUpsert {
                    account_id,
                    room_id: DEAD_ROOM,
                    event_type: "m.room.member",
                    state_key: "@leaver:localhost",
                    event_id: "$joined",
                    sender: "@leaver:localhost",
                    origin_ts: 1_000,
                    content: Some(joined),
                },
                Some("@leaver:localhost"),
            )
            .await
            .expect("state");
        let listed = || async {
            !store
                .list_rooms(Some(account_id))
                .await
                .expect("rooms")
                .is_empty()
        };
        assert!(listed().await, "the stale room is listed before the leave");

        let client = restored_client(
            addr,
            matrix_sdk::config::RequestConfig::new().disable_retry(),
        )
        .await;
        let config = axon_core::SyncConfig {
            purge_on_leave,
            ..Default::default()
        };
        let (gateway, _manager) = gateway_configured(client, account_id, config).await;
        let mut live = gateway.live_tx.subscribe();
        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Ok(LeaveOutcome::LeftUnsynced)),
            "the homeserver accepted the leave, got {outcome:?}"
        );
        assert!(
            listed().await,
            "the leave itself must not read or store the membership"
        );
        let record = gateway.store_departure(account_id, DEAD_ROOM).await.ok();
        let mut invalidated = Vec::new();
        while let Ok(frame) = live.try_recv() {
            let LiveFrame::RoomDetailsChanged(frame) = frame else {
                panic!("unexpected frame {frame:?}");
            };
            assert_eq!(
                (frame.account_id, frame.room_id.as_str()),
                (account_id, DEAD_ROOM)
            );
            invalidated.extend(frame.sources);
        }

        let listed = listed().await;
        let stored = store
            .room_state(account_id, DEAD_ROOM, "m.room.member", "@leaver:localhost")
            .await
            .expect("state")
            .expect("a membership row")
            .event_id;
        store.retry_room_purges().await.expect("purge pass");
        let history = store
            .get_event(account_id, "$joined")
            .await
            .expect("event")
            .is_some();
        store.delete_account_row(account_id).await.expect("cleanup");
        AfterLeave {
            record,
            listed,
            stored,
            history,
            invalidated,
        }
    }

    /// A room left while Axon had no working session: a new session's first
    /// sync never mentions it, so nothing but this leave can unlist it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn leaving_a_room_the_sdk_does_not_know_unlists_it() {
        for membership in ["leave", "ban"] {
            assert_eq!(
                leave_unknown_room((StatusCode::OK, own_membership(membership)), false).await,
                AfterLeave::unlisted(),
                "{membership}"
            );
        }
    }

    /// ADR 0044's `purge_on_leave` applies to this departure like any other,
    /// and only to a departure.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn leaving_a_room_the_sdk_does_not_know_honors_purge_on_leave() {
        assert_eq!(
            leave_unknown_room((StatusCode::OK, own_membership("leave")), true).await,
            AfterLeave {
                history: false,
                ..AfterLeave::unlisted()
            }
        );
        assert_eq!(
            leave_unknown_room((StatusCode::OK, own_membership("join")), true).await,
            AfterLeave::untouched(Some(DepartureRecord::NotDeparted))
        );
    }

    /// Only the homeserver's own leave or ban unlists the room. Anything else
    /// keeps it and its stored membership.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_unproven_departure_keeps_the_room_listed() {
        let mut other = own_membership("leave");
        other["state_key"] = json!("@someone-else:localhost");
        // Dated before the stored join, so the store refuses it.
        let mut older = own_membership("leave");
        older["origin_server_ts"] = json!(500);
        for (state, record) in [
            // Rejoined from another client since.
            (
                (StatusCode::OK, own_membership("join")),
                Some(DepartureRecord::NotDeparted),
            ),
            ((StatusCode::OK, older), Some(DepartureRecord::Unchanged)),
            ((StatusCode::OK, other), None),
            // A homeserver that ignores `format=event`.
            ((StatusCode::OK, json!({ "membership": "leave" })), None),
            // Synapse, for a room the account has forgotten.
            (
                (
                    StatusCode::FORBIDDEN,
                    json!({ "errcode": "M_FORBIDDEN", "error": "not in room" }),
                ),
                None,
            ),
        ] {
            assert_eq!(
                leave_unknown_room(state.clone(), false).await,
                AfterLeave::untouched(record),
                "{state:?} must not change the stored membership"
            );
        }
    }

    /// Anything outside both sets is still a plain failure the client can
    /// retry — the new outcome did not widen what counts as success.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_unrelated_failure_is_still_an_error() {
        let account_id = Uuid::new_v4();
        let addr = serve(leave_router(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "errcode": "M_BAD_JSON", "error": "malformed" }),
        ))
        .await;
        let (gateway, manager) = gateway_for(addr, account_id).await;

        let call = gateway.interactive_call(account_id);
        let outcome = gateway.leave(account_id, DEAD_ROOM).await;
        assert!(
            matches!(outcome, Err(GatewayError::Overloaded(_))),
            "an unclassified failure must stay retryable, got {outcome:?}"
        );
        assert!(
            !manager.is_room_dead(account_id, &dead_room_id()),
            "a failure must not mark the room dead"
        );
        // A 503 is load, so the interactive call halves the account's gate
        // (ADR 0122 decision 1).
        call.finish(&Ok(outcome));
        let gates = manager.homeserver_gates().snapshot();
        assert_eq!(gates.len(), 1, "{gates:?}");
        assert_eq!(gates[0].limit, 1, "{gates:?}");
    }
}

/// ADR 0145 § 1 through a real [`SdkGateway`] and matrix-sdk's
/// `NotificationSettings`, against a stand-in homeserver that records each
/// push-rule write. The client is shared with [`disowned_room_tests`]'s
/// harness; it joins one room and has no synced push rules, so its rules
/// start as the server defaults.
#[cfg(test)]
mod notification_settings_tests {
    use std::sync::{Arc, Mutex};

    use axon_core::{
        AccountNotificationSettingsChange, DefaultNotificationMode, KeywordChange, NewKeyword,
        NotificationDefaultsChange, RoomNotificationMode, RoomNotificationSetting,
        RoomNotificationState,
    };
    use axum::http::{Method, StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::{Json, Router};
    use serde_json::json;
    use uuid::Uuid;

    use super::disowned_room_tests::{gateway_for, serve};
    use super::*;

    const ROOM: &str = "!notify:localhost";

    type Writes = Arc<Mutex<Vec<(Method, String)>>>;

    /// How the stand-in homeserver behaves beyond recording writes.
    #[derive(Clone, Copy, Default)]
    struct Behavior {
        /// How long each push-rule write takes to answer.
        write_delay: std::time::Duration,
        /// Fail the room's encryption-state lookup with a `500` instead of
        /// the `404` that reads as unencrypted.
        encryption_lookup_fails: bool,
        /// Answer every push-rule write so, instead of accepting it.
        refusal: Option<Refusal>,
        /// Have no push rules: enabling or deleting one is a `404`.
        rules_gone: bool,
    }

    #[derive(Clone, Copy)]
    enum Refusal {
        /// A Matrix error.
        Status(StatusCode, &'static str),
        /// The connection breaks while the response is read.
        Broken,
    }

    /// A homeserver that lets the client join [`ROOM`], says the room is not
    /// encrypted, and records every push-rule write, accepting it unless
    /// `behavior` refuses it.
    fn homeserver(writes: Writes, behavior: Behavior, lookups: Arc<Mutex<u32>>) -> Router {
        Router::new().fallback(move |method: Method, uri: Uri| {
            let writes = writes.clone();
            let lookups = lookups.clone();
            async move {
                let path = uri.path().to_owned();
                if path.contains("/join") {
                    return Json(json!({ "room_id": ROOM })).into_response();
                }
                if path.contains("/pushrules/") {
                    let needs_rule = method == Method::DELETE || path.ends_with("/enabled");
                    writes.lock().unwrap().push((method, path));
                    tokio::time::sleep(behavior.write_delay).await;
                    let absent = Refusal::Status(StatusCode::NOT_FOUND, "M_NOT_FOUND");
                    let gone = (behavior.rules_gone && needs_rule).then_some(absent);
                    return match behavior.refusal.or(gone) {
                        None => Json(json!({})).into_response(),
                        Some(Refusal::Status(status, errcode)) => {
                            (status, Json(json!({ "errcode": errcode, "error": "no" })))
                                .into_response()
                        }
                        Some(Refusal::Broken) => {
                            let broken = Err::<&str, _>(std::io::Error::other("cut off"));
                            axum::body::Body::from_stream(futures_util::stream::iter([broken]))
                                .into_response()
                        }
                    };
                }
                if path.contains("/state/m.room.encryption") {
                    *lookups.lock().unwrap() += 1;
                    if behavior.encryption_lookup_fails {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "errcode": "M_UNKNOWN", "error": "boom" })),
                        )
                            .into_response();
                    }
                }
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "errcode": "M_NOT_FOUND", "error": "absent" })),
                )
                    .into_response()
            }
        })
    }

    async fn joined(writes: Writes) -> (SdkGateway, ClientManager, Uuid) {
        joined_with(writes, Behavior::default(), Arc::default()).await
    }

    async fn joined_with(
        writes: Writes,
        behavior: Behavior,
        lookups: Arc<Mutex<u32>>,
    ) -> (SdkGateway, ClientManager, Uuid) {
        let account_id = Uuid::new_v4();
        let addr = serve(homeserver(writes, behavior, lookups)).await;
        let (gateway, manager) = gateway_for(addr, account_id).await;
        manager
            .cached(account_id)
            .expect("injected client")
            .join_room_by_id(&RoomId::parse(ROOM).unwrap())
            .await
            .expect("join");
        (gateway, manager, account_id)
    }

    fn state(
        setting: RoomNotificationSetting,
        effective: RoomNotificationMode,
    ) -> RoomNotificationState {
        RoomNotificationState { setting, effective }
    }

    /// The write and every later read go through one view, so a read right
    /// after a write sees it before sync echoes the rules. A fresh view per
    /// call would read the stale stored rules here, and would skip a later
    /// write that it wrongly thought was already in place.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_room_mode_reads_back_at_once_and_default_deletes_it() {
        let writes = Writes::default();
        let (gateway, _manager, account_id) = joined(writes.clone()).await;
        let rule_path = format!("/_matrix/client/v3/pushrules/global/override/{ROOM}");

        assert_eq!(
            gateway
                .room_notification_mode(account_id, ROOM)
                .await
                .unwrap(),
            state(
                RoomNotificationSetting::Default,
                RoomNotificationMode::AllMessages
            ),
            "server-default rules: a group room notifies for every message"
        );

        let mute = RoomNotificationSetting::Mode(RoomNotificationMode::Mute);
        let after = gateway
            .set_room_notification_mode(account_id, ROOM, mute)
            .await
            .unwrap();
        assert_eq!(after, state(mute, RoomNotificationMode::Mute));
        assert_eq!(
            gateway
                .room_notification_mode(account_id, ROOM)
                .await
                .unwrap(),
            after,
            "a later read sees the write without waiting for sync"
        );
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[(Method::PUT, rule_path.clone())],
            "mute is the SDK's override rule named by the room"
        );

        writes.lock().unwrap().clear();
        let mentions = RoomNotificationSetting::Mode(RoomNotificationMode::MentionsAndKeywordsOnly);
        assert_eq!(
            gateway
                .set_room_notification_mode(account_id, ROOM, mentions)
                .await
                .unwrap(),
            state(mentions, RoomNotificationMode::MentionsAndKeywordsOnly)
        );
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[
                (
                    Method::PUT,
                    format!("/_matrix/client/v3/pushrules/global/room/{ROOM}")
                ),
                (Method::DELETE, rule_path.clone()),
            ],
            "the room rule replaces the mute rule"
        );

        writes.lock().unwrap().clear();
        assert_eq!(
            gateway
                .set_room_notification_mode(account_id, ROOM, RoomNotificationSetting::Default)
                .await
                .unwrap(),
            state(
                RoomNotificationSetting::Default,
                RoomNotificationMode::AllMessages
            )
        );
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[(
                Method::DELETE,
                format!("/_matrix/client/v3/pushrules/global/room/{ROOM}")
            )],
            "default deletes the room's own rule"
        );

        writes.lock().unwrap().clear();
        gateway
            .set_room_notification_mode(account_id, ROOM, RoomNotificationSetting::Default)
            .await
            .unwrap();
        assert!(
            writes.lock().unwrap().is_empty(),
            "a room already on default needs no write"
        );
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_unknown_room_is_not_found() {
        let (gateway, _manager, account_id) = joined(Writes::default()).await;
        let err = gateway
            .room_notification_mode(account_id, "!elsewhere:localhost")
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::RoomNotFound(_)), "{err:?}");
    }

    /// `all_disabled` is the master rule: written only when it changes, read
    /// back at once, and leaving the defaults alone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn disabling_everything_toggles_the_master_rule() {
        let writes = Writes::default();
        let (gateway, _manager, account_id) = joined(writes.clone()).await;
        let before = gateway.notification_settings(account_id).await.unwrap();
        assert!(!before.all_disabled);
        let set = |all_disabled| AccountNotificationSettingsChange {
            all_disabled: Some(all_disabled),
            ..Default::default()
        };
        let master = (
            Method::PUT,
            "/_matrix/client/v3/pushrules/global/override/.m.rule.master/enabled".to_owned(),
        );

        for disabled in [true, false] {
            writes.lock().unwrap().clear();
            let after = gateway
                .set_notification_settings(account_id, set(disabled))
                .await
                .unwrap();
            assert_eq!(after.all_disabled, disabled);
            assert_eq!(after.defaults, before.defaults);
            assert_eq!(
                gateway.notification_settings(account_id).await.unwrap(),
                after
            );
            assert_eq!(
                writes.lock().unwrap().as_slice(),
                std::slice::from_ref(&master)
            );

            writes.lock().unwrap().clear();
            gateway
                .set_notification_settings(account_id, set(disabled))
                .await
                .unwrap();
            assert!(writes.lock().unwrap().is_empty(), "no change, no write");
        }
    }

    /// A ruleset without the master rule cannot turn everything off. The error
    /// names the rule, and the defaults in the same change are not written.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn disabling_everything_without_a_master_rule_writes_nothing() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "underride": [{
                "rule_id": ".m.rule.message",
                "default": true,
                "enabled": true,
                "conditions": [
                    { "kind": "event_match", "key": "type", "pattern": "m.room.message" }
                ],
                "actions": ["notify"]
            }] }),
        )
        .await;
        assert!(
            !gateway
                .notification_settings(account_id)
                .await
                .unwrap()
                .all_disabled
        );

        let change = AccountNotificationSettingsChange {
            all_disabled: Some(true),
            keyword: None,
            defaults: NotificationDefaultsChange {
                group_unencrypted: Some(DefaultNotificationMode::MentionsAndKeywordsOnly),
                ..Default::default()
            },
        };
        let err = gateway
            .set_notification_settings(account_id, change)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GatewayError::Upstream(message) if message.contains(".m.rule.master")),
            "{err:?}"
        );
        assert!(writes.lock().unwrap().is_empty());
    }

    /// Give the client `global` as the push rules sync last stored. Call it
    /// before the first settings call, which builds the view from them.
    async fn store_push_rules(
        manager: &ClientManager,
        account_id: Uuid,
        global: serde_json::Value,
    ) {
        let mut changes = matrix_sdk::StateChanges::default();
        changes.account_data.insert(
            "m.push_rules".into(),
            serde_json::from_value(json!({
                "type": "m.push_rules",
                "content": { "global": global }
            }))
            .unwrap(),
        );
        manager
            .cached(account_id)
            .expect("injected client")
            .state_store()
            .save_changes(&changes)
            .await
            .unwrap();
    }

    fn content_rule(rule_id: &str, pattern: &str, enabled: bool) -> serde_json::Value {
        json!({
            "rule_id": rule_id,
            "pattern": pattern,
            "default": false,
            "enabled": enabled,
            "actions": ["notify"]
        })
    }

    fn content_path(rule: &str) -> String {
        format!("/_matrix/client/v3/pushrules/global/content/{rule}")
    }

    fn adding(text: &str) -> AccountNotificationSettingsChange {
        AccountNotificationSettingsChange {
            keyword: Some(KeywordChange::Add(NewKeyword::parse(text).unwrap())),
            ..Default::default()
        }
    }

    fn removing(text: &str) -> AccountNotificationSettingsChange {
        AccountNotificationSettingsChange {
            keyword: Some(KeywordChange::Remove(text.to_owned())),
            ..Default::default()
        }
    }

    /// Each keyword is one `content` rule. Adding or removing one leaves the
    /// others and the rest of the settings alone, and a change that is
    /// already in place writes nothing.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn keywords_are_added_and_removed_one_at_a_time() {
        let writes = Writes::default();
        let (gateway, _manager, account_id) = joined(writes.clone()).await;
        let before = gateway.notification_settings(account_id).await.unwrap();
        assert!(
            before.keywords.is_empty(),
            "the server-default rule for the username is not a keyword"
        );

        let steps = [
            (
                adding("release notes"),
                vec![(Method::PUT, content_path("release%20notes"))],
                vec!["release notes"],
            ),
            (
                adding("Axon"),
                vec![(Method::PUT, content_path("Axon"))],
                vec!["Axon", "release notes"],
            ),
            (adding("axon"), vec![], vec!["Axon", "release notes"]),
            (removing("axon"), vec![], vec!["Axon", "release notes"]),
            (
                removing("Axon"),
                vec![(Method::DELETE, content_path("Axon"))],
                vec!["release notes"],
            ),
        ];
        for (change, written, keywords) in steps {
            writes.lock().unwrap().clear();
            let after = gateway
                .set_notification_settings(account_id, change)
                .await
                .unwrap();
            assert_eq!(after.keywords, keywords);
            assert_eq!(after.defaults, before.defaults);
            assert_eq!(after.all_disabled, before.all_disabled);
            assert_eq!(writes.lock().unwrap().as_slice(), written.as_slice());
            assert_eq!(
                gateway.notification_settings(account_id).await.unwrap(),
                after,
                "a later read sees the write without waiting for sync"
            );
        }
    }

    /// Rules another client made: a disabled keyword does not notify, so it
    /// is not listed; adding it enables its rule, and removing it deletes
    /// every rule for it. A rule id that differs from its pattern, and a
    /// pattern Axon would refuse, can both be removed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn keywords_from_another_client_can_be_enabled_and_removed() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [
                content_rule("off", "off", false),
                content_rule("also-off", "also off", false),
                content_rule("rule-1", "and/or", true),
            ] }),
        )
        .await;
        assert_eq!(
            gateway
                .notification_settings(account_id)
                .await
                .unwrap()
                .keywords,
            ["and/or"]
        );

        let steps = [
            (
                adding("off"),
                (Method::PUT, content_path("off/enabled")),
                vec!["and/or", "off"],
            ),
            (
                removing("also off"),
                (Method::DELETE, content_path("also-off")),
                vec!["and/or", "off"],
            ),
            (
                removing("and/or"),
                (Method::DELETE, content_path("rule-1")),
                vec!["off"],
            ),
        ];
        for (change, written, keywords) in steps {
            writes.lock().unwrap().clear();
            let after = gateway
                .set_notification_settings(account_id, change)
                .await
                .unwrap();
            assert_eq!(after.keywords, keywords);
            assert_eq!(
                writes.lock().unwrap().as_slice(),
                std::slice::from_ref(&written)
            );
        }
    }

    /// Push rules ignore case, so a disabled rule for another spelling is
    /// enabled instead of getting a second rule beside it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn adding_a_keyword_enables_a_disabled_rule_in_another_case() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [content_rule("rule-1", "Axon", false)] }),
        )
        .await;
        let after = gateway
            .set_notification_settings(account_id, adding("axon"))
            .await
            .unwrap();
        assert_eq!(after.keywords, ["Axon"]);
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            [(Method::PUT, content_path("rule-1/enabled"))]
        );
    }

    /// A new rule's id is its keyword, so adding one whose name another
    /// client used as the id of a different keyword's rule would replace that
    /// rule. It is refused before anything is written.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn adding_a_keyword_never_replaces_a_different_one() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [content_rule("deploy", "release", true)] }),
        )
        .await;
        let change = AccountNotificationSettingsChange {
            all_disabled: Some(true),
            ..adding("deploy")
        };
        let err = gateway
            .set_notification_settings(account_id, change)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GatewayError::Invalid(message)
                if !message.contains("deploy") && !message.contains("release")),
            "{err:?}"
        );
        assert!(writes.lock().unwrap().is_empty());
        let settings = gateway.notification_settings(account_id).await.unwrap();
        assert_eq!(settings.keywords, ["release"]);

        // Once that keyword is gone, so is its hold on the name.
        for (change, keywords) in [
            (removing("release"), vec![]),
            (adding("deploy"), vec!["deploy"]),
        ] {
            let after = gateway
                .set_notification_settings(account_id, change)
                .await
                .unwrap();
            assert_eq!(after.keywords, keywords);
        }
    }

    /// A rule without a `notify` action does not notify, so it is not a
    /// listed keyword, and adding that keyword replaces the rule.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_rule_that_does_not_notify_is_not_a_keyword_until_added() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        let mut silent = content_rule("rule-1", "Quiet", true);
        silent["actions"] = json!([]);
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [silent, content_rule("quiet", "quiet", false)] }),
        )
        .await;
        let before = gateway.notification_settings(account_id).await.unwrap();
        assert!(before.keywords.is_empty());

        let after = gateway
            .set_notification_settings(account_id, adding("quiet"))
            .await
            .unwrap();
        assert_eq!(after.keywords, ["quiet"]);
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            [
                (Method::DELETE, content_path("rule-1")),
                (Method::DELETE, content_path("quiet")),
                (Method::PUT, content_path("quiet")),
            ]
        );
    }

    /// The first rule that matches a message decides. A keyword behind an
    /// enabled rule that does not notify is therefore not listed, and adding
    /// it replaces both; one in front of such a rule already notifies.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_first_rule_for_a_keyword_decides_whether_it_notifies() {
        let mut silent = content_rule("rule-1", "Quiet", true);
        silent["actions"] = json!([]);
        let notifying = content_rule("quiet", "quiet", true);
        for (rules, listed, written) in [
            (
                [silent.clone(), notifying.clone()],
                vec![],
                vec![
                    (Method::DELETE, content_path("rule-1")),
                    (Method::DELETE, content_path("quiet")),
                    (Method::PUT, content_path("quiet")),
                ],
            ),
            ([notifying, silent], vec!["quiet"], vec![]),
        ] {
            let writes = Writes::default();
            let (gateway, manager, account_id) = joined(writes.clone()).await;
            store_push_rules(&manager, account_id, json!({ "content": rules })).await;
            let before = gateway.notification_settings(account_id).await.unwrap();
            assert_eq!(before.keywords, listed);

            let after = gateway
                .set_notification_settings(account_id, adding("quiet"))
                .await
                .unwrap();
            assert_eq!(after.keywords, ["quiet"]);
            assert_eq!(writes.lock().unwrap().as_slice(), written);
        }
    }

    /// The view can still hold a disabled rule another client has deleted.
    /// Enabling it finds nothing, so the keyword gets a new rule.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn adding_a_keyword_whose_disabled_rule_is_gone_writes_a_new_one() {
        let writes = Writes::default();
        let behavior = Behavior {
            rules_gone: true,
            ..Default::default()
        };
        let (gateway, manager, account_id) =
            joined_with(writes.clone(), behavior, Arc::default()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [content_rule("rule-1", "Axon", false)] }),
        )
        .await;
        let after = gateway
            .set_notification_settings(account_id, adding("axon"))
            .await
            .unwrap();
        assert_eq!(after.keywords, ["axon"]);
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            [
                (Method::PUT, content_path("rule-1/enabled")),
                (Method::DELETE, content_path("rule-1")),
                (Method::PUT, content_path("axon")),
            ]
        );
    }

    /// The view can still list a keyword another client has removed. Asking
    /// to remove it then succeeds, and it is no longer listed.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn removing_a_keyword_the_homeserver_no_longer_has_succeeds() {
        let writes = Writes::default();
        let behavior = Behavior {
            refusal: Some(Refusal::Status(StatusCode::NOT_FOUND, "M_NOT_FOUND")),
            ..Default::default()
        };
        let (gateway, manager, account_id) =
            joined_with(writes.clone(), behavior, Arc::default()).await;
        store_push_rules(
            &manager,
            account_id,
            json!({ "content": [content_rule("gone", "gone", true)] }),
        )
        .await;
        let after = gateway
            .set_notification_settings(account_id, removing("gone"))
            .await
            .unwrap();
        assert!(after.keywords.is_empty());
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            [(Method::DELETE, content_path("gone"))]
        );
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// matrix-sdk logs a failed request with its URL, which for a keyword's
    /// rule ends in the keyword. The vendored SDK is patched to leave it out,
    /// whichever write fails and however.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_failed_keyword_write_does_not_log_the_keyword() {
        use tracing::instrument::WithSubscriber;

        // With one dispatcher registered, a parallel test can cache a log
        // line as disabled for this one too.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        for refusal in [
            Refusal::Status(StatusCode::BAD_REQUEST, "M_UNKNOWN"),
            Refusal::Broken,
        ] {
            let behavior = Behavior {
                refusal: Some(refusal),
                ..Default::default()
            };
            let (gateway, manager, account_id) =
                joined_with(Writes::default(), behavior, Arc::default()).await;
            store_push_rules(
                &manager,
                account_id,
                json!({ "content": [
                    content_rule("topsecret-on", "topsecret-on", true),
                    content_rule("topsecret-off", "topsecret-off", false),
                ] }),
            )
            .await;
            for change in [
                adding("topsecret new"),
                adding("topsecret-off"),
                removing("topsecret-on"),
            ] {
                let logs = CapturedLogs::default();
                let writer = logs.clone();
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::INFO)
                    .with_writer(move || writer.clone())
                    .finish();
                let err = gateway
                    .set_notification_settings(account_id, change)
                    .with_subscriber(subscriber)
                    .await
                    .unwrap_err();
                let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
                assert!(logs.contains("pushrules/global/content/***"), "{logs}");
                assert!(logs.contains("Error while sending request"), "{logs}");
                assert!(!logs.contains("topsecret"), "{logs}");
                assert!(!format!("{err:?} {err}").contains("topsecret"), "{err:?}");
            }
        }
    }

    /// A keyword past the limit is refused before anything is written, the
    /// other settings in the same change included.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_keyword_past_the_limit_writes_nothing() {
        let writes = Writes::default();
        let (gateway, manager, account_id) = joined(writes.clone()).await;
        let rules: Vec<_> = (0..axon_core::MAX_KEYWORDS)
            .map(|n| content_rule(&format!("word{n}"), &format!("word{n}"), true))
            .collect();
        store_push_rules(&manager, account_id, json!({ "content": rules })).await;

        let change = AccountNotificationSettingsChange {
            all_disabled: Some(true),
            ..adding("another")
        };
        let err = gateway
            .set_notification_settings(account_id, change)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, GatewayError::Invalid(message) if !message.contains("another")),
            "{err:?}"
        );
        assert!(writes.lock().unwrap().is_empty());
    }

    /// Only the kinds whose default changes are written, and the room's
    /// effective mode follows its kind's default.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn account_defaults_write_only_what_changes() {
        let writes = Writes::default();
        let (gateway, _manager, account_id) = joined(writes.clone()).await;

        let before = gateway.notification_settings(account_id).await.unwrap();
        for kind in axon_core::RoomKind::ALL {
            assert_eq!(
                before.defaults.get(kind),
                DefaultNotificationMode::AllMessages,
                "{kind:?}"
            );
        }

        let change = AccountNotificationSettingsChange {
            all_disabled: None,
            keyword: None,
            defaults: NotificationDefaultsChange {
                group_unencrypted: Some(DefaultNotificationMode::MentionsAndKeywordsOnly),
                // Already the default: no write.
                group_encrypted: Some(DefaultNotificationMode::AllMessages),
                ..Default::default()
            },
        };
        let after = gateway
            .set_notification_settings(account_id, change)
            .await
            .unwrap();
        assert_eq!(
            after.defaults.group_unencrypted,
            DefaultNotificationMode::MentionsAndKeywordsOnly
        );
        assert_eq!(
            after.defaults.group_encrypted,
            DefaultNotificationMode::AllMessages
        );
        assert_eq!(
            after.defaults.one_to_one_unencrypted,
            DefaultNotificationMode::AllMessages
        );
        assert_eq!(
            gateway.notification_settings(account_id).await.unwrap(),
            after
        );

        let written = writes.lock().unwrap().clone();
        assert!(
            written.iter().all(|(_, path)| path.contains("/underride/")),
            "{written:?}"
        );
        assert!(
            written.iter().any(|(method, path)| *method == Method::PUT
                && path.ends_with("/underride/.m.rule.message/actions")),
            "{written:?}"
        );
        assert!(
            !written
                .iter()
                .any(|(_, path)| path.contains(".m.rule.encrypted/")),
            "an unchanged default is not written: {written:?}"
        );

        assert_eq!(
            gateway
                .room_notification_mode(account_id, ROOM)
                .await
                .unwrap(),
            state(
                RoomNotificationSetting::Default,
                RoomNotificationMode::MentionsAndKeywordsOnly
            ),
            "an unencrypted group room on default follows its kind's new default"
        );
    }

    /// Review of the first draft: two overlapping writes each built their
    /// delete list from the same snapshot, so neither removed the other's
    /// rule and the room kept a mute rule beside an all-messages one, which
    /// reads as muted. Under the view's write lock the second write sees the
    /// first, replaces its rule, and the room ends on the later mode.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn overlapping_room_writes_take_turns() {
        let writes = Writes::default();
        let behavior = Behavior {
            write_delay: std::time::Duration::from_millis(200),
            ..Behavior::default()
        };
        let (gateway, _manager, account_id) =
            joined_with(writes.clone(), behavior, Arc::default()).await;
        let mute = RoomNotificationSetting::Mode(RoomNotificationMode::Mute);
        let all = RoomNotificationSetting::Mode(RoomNotificationMode::AllMessages);

        let (first, second) = tokio::join!(
            gateway.set_room_notification_mode(account_id, ROOM, mute),
            gateway.set_room_notification_mode(account_id, ROOM, all),
        );
        assert_eq!(first.unwrap(), state(mute, RoomNotificationMode::Mute));
        assert_eq!(
            second.unwrap(),
            state(all, RoomNotificationMode::AllMessages)
        );
        assert_eq!(
            gateway
                .room_notification_mode(account_id, ROOM)
                .await
                .unwrap(),
            state(all, RoomNotificationMode::AllMessages),
            "the later write wins"
        );
        assert!(
            writes.lock().unwrap().contains(&(
                Method::DELETE,
                format!("/_matrix/client/v3/pushrules/global/override/{ROOM}")
            )),
            "the second write deletes the first's mute rule: {:?}",
            writes.lock().unwrap()
        );
    }

    /// Review of the first draft: a mode of the room's own needs no
    /// encryption lookup, so a failing lookup cannot turn a write that landed
    /// into an error. Only `default` needs the room's kind, and its write
    /// still stands when the lookup fails afterwards.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn only_a_room_on_default_needs_its_encryption_state() {
        let writes = Writes::default();
        let lookups = Arc::new(Mutex::new(0));
        let behavior = Behavior {
            encryption_lookup_fails: true,
            ..Behavior::default()
        };
        let (gateway, _manager, account_id) =
            joined_with(writes.clone(), behavior, lookups.clone()).await;
        let mute = RoomNotificationSetting::Mode(RoomNotificationMode::Mute);

        assert_eq!(
            gateway
                .set_room_notification_mode(account_id, ROOM, mute)
                .await
                .unwrap(),
            state(mute, RoomNotificationMode::Mute)
        );
        assert_eq!(
            gateway
                .room_notification_mode(account_id, ROOM)
                .await
                .unwrap(),
            state(mute, RoomNotificationMode::Mute)
        );
        assert_eq!(
            *lookups.lock().unwrap(),
            0,
            "a mode of its own needs no kind"
        );

        writes.lock().unwrap().clear();
        let err = gateway
            .set_room_notification_mode(account_id, ROOM, RoomNotificationSetting::Default)
            .await
            .expect_err("the default's effective mode needs the encryption state");
        assert!(!matches!(err, GatewayError::PushRulesChanged), "{err:?}");
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[(
                Method::DELETE,
                format!("/_matrix/client/v3/pushrules/global/override/{ROOM}")
            )],
            "the write landed before the lookup failed"
        );
        assert!(*lookups.lock().unwrap() > 0);
    }

    /// The room list's copy of a mode follows Axon's own write without
    /// waiting for sync, which is the only thing matrix-sdk signals, and is
    /// stored before the frame that tells clients to read it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_mode_write_reaches_the_room_list_before_its_frame() {
        use axon_core::RoomListNotification;
        use tokio_util::sync::CancellationToken;

        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        let account_id = store
            .upsert_account(
                &format!("@modes-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account")
            .account_id;
        let addr = serve(homeserver(
            Writes::default(),
            Behavior::default(),
            Arc::default(),
        ))
        .await;
        let (gateway, manager) = gateway_for(addr, account_id).await;
        let client = manager.cached(account_id).expect("injected client");
        client
            .join_room_by_id(&RoomId::parse(ROOM).unwrap())
            .await
            .expect("join");

        let view = client.notifications().get(&client).await;
        let signals = crate::room_modes::Signals {
            rules: view.subscribe_to_changes(),
            written: client.notifications().written(),
            rooms: client.room_info_notable_update_receiver(),
        };
        let modes = crate::room_modes::SdkRoomModes::new(
            (*client).clone(),
            view,
            store.clone(),
            account_id,
        )
        .await;
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(crate::room_modes::watch(
            signals,
            modes,
            account_id,
            live_tx,
            cancel.clone(),
        ));
        let mut stored_at_next_frame = async || {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(10), live_rx.recv())
                .await
                .expect("a frame")
                .expect("open bus");
            assert!(matches!(frame, LiveFrame::NotificationSettingsChanged(_)));
            store
                .room_notification_modes(account_id)
                .await
                .expect("stored modes")
                .get(ROOM)
                .copied()
        };

        assert_eq!(
            stored_at_next_frame().await,
            Some(RoomListNotification {
                setting: RoomNotificationSetting::Default,
                // Encryption is not known locally, but the server defaults
                // agree, so the list needs no lookup.
                effective: Some(RoomNotificationMode::AllMessages),
            }),
            "the run's first capture"
        );
        let mute = RoomNotificationSetting::Mode(RoomNotificationMode::Mute);
        gateway
            .set_room_notification_mode(account_id, ROOM, mute)
            .await
            .unwrap();
        assert_eq!(
            stored_at_next_frame().await,
            Some(RoomListNotification {
                setting: mute,
                effective: Some(RoomNotificationMode::Mute),
            })
        );

        cancel.cancel();
        task.await.unwrap();
        store.delete_account_row(account_id).await.unwrap();
    }
}

/// `m.direct` edits through a real [`SdkGateway`], against a stand-in
/// homeserver that keeps the account data.
#[cfg(test)]
mod direct_tests {
    use axum::body::Bytes;
    use axum::http::{Method, StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::{Json, Router};
    use serde_json::{json, Value};

    use super::disowned_room_tests::{gateway_for, serve};
    use super::*;

    const ROOM: &str = "!dm:localhost";
    const OTHER: &str = "!other:localhost";
    const ME: &str = "@leaver:localhost";

    /// The homeserver's `m.direct`, and how many times it was written.
    #[derive(Default)]
    struct Direct {
        content: Option<Value>,
        writes: usize,
    }

    /// Joins any room, says each has `members`, and stores `m.direct`. The
    /// read waits a moment, so overlapping edits would read the same map.
    fn homeserver(direct: Arc<Mutex<Direct>>, members: Vec<String>) -> Router {
        Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
            let direct = direct.clone();
            let members = members.clone();
            async move {
                let path = uri.path().to_owned();
                if path.contains("/join") {
                    let room = if path.contains("other") { OTHER } else { ROOM };
                    return Json(json!({ "room_id": room })).into_response();
                }
                if path.ends_with("/members") {
                    let chunk: Vec<Value> = members
                        .iter()
                        .enumerate()
                        .map(|(index, user_id)| {
                            json!({
                                "type": "m.room.member",
                                "state_key": user_id,
                                "sender": user_id,
                                "event_id": format!("$member{index}"),
                                "room_id": ROOM,
                                "origin_server_ts": 1,
                                "content": { "membership": "join" },
                            })
                        })
                        .collect();
                    return Json(json!({ "chunk": chunk })).into_response();
                }
                if path.ends_with("/account_data/m.direct") {
                    if method == Method::PUT {
                        let mut direct = direct.lock().unwrap();
                        direct.content = Some(serde_json::from_slice(&body).unwrap());
                        direct.writes += 1;
                        return Json(json!({})).into_response();
                    }
                    let content = direct.lock().unwrap().content.clone();
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if let Some(content) = content {
                        return Json(content).into_response();
                    }
                }
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "errcode": "M_NOT_FOUND", "error": "absent" })),
                )
                    .into_response()
            }
        })
    }

    struct Fixture {
        gateway: SdkGateway,
        store: Store,
        account_id: Uuid,
        direct: Arc<Mutex<Direct>>,
        live: broadcast::Receiver<LiveFrame>,
    }

    impl Fixture {
        async fn new(content: Option<Value>, others: &[String]) -> Self {
            let url =
                std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
            let store = Store::connect(&url, 5).await.expect("connect + migrate");
            let account_id = store
                .upsert_account(
                    &format!("@direct-{}:localhost", Uuid::new_v4()),
                    "https://hs.example.org",
                )
                .await
                .expect("account")
                .account_id;
            let direct = Arc::new(Mutex::new(Direct { content, writes: 0 }));
            let members = others.iter().cloned().chain([ME.to_owned()]).collect();
            let addr = serve(homeserver(direct.clone(), members)).await;
            let (_, manager) = gateway_for(addr, account_id).await;
            for room in [ROOM, OTHER] {
                manager
                    .cached(account_id)
                    .expect("injected client")
                    .join_room_by_id(&RoomId::parse(room).unwrap())
                    .await
                    .expect("join");
            }
            let (live_tx, live) = broadcast::channel(16);
            Self {
                gateway: SdkGateway::new(manager, store.clone(), live_tx),
                store,
                account_id,
                direct,
                live,
            }
        }

        async fn set(&self, room_id: &str, direct: bool) -> Result<(), GatewayError> {
            self.gateway
                .set_direct(self.account_id, room_id, direct)
                .await
        }

        fn upstream(&self) -> (Option<Value>, usize) {
            let direct = self.direct.lock().unwrap();
            (direct.content.clone(), direct.writes)
        }

        async fn local(&self) -> Option<Value> {
            self.store
                .account_data(self.account_id, None, "m.direct")
                .await
                .expect("read")
                .map(|row| row.content)
        }
    }

    /// The edit starts from the homeserver's map, not the local copy, which
    /// here has never synced and is empty. Both copies then agree, and
    /// clients are told.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn marking_and_unmarking_keep_other_rooms_and_update_the_local_copy() {
        let start = json!({ "@alice:localhost": ["!older:localhost"] });
        let mut f = Fixture::new(
            Some(start.clone()),
            &["@alice:localhost".into(), "@bob:localhost".into()],
        )
        .await;

        f.set(ROOM, true).await.unwrap();
        let marked = json!({
            "@alice:localhost": ["!older:localhost", ROOM],
            "@bob:localhost": [ROOM],
        });
        assert_eq!(f.upstream(), (Some(marked.clone()), 1));
        assert_eq!(f.local().await, Some(marked.clone()));
        let LiveFrame::AccountDataChanged(frame) = f.live.try_recv().expect("a frame") else {
            panic!("expected account_data.changed");
        };
        assert_eq!(frame.event_type, "m.direct");
        assert_eq!(frame.room_id, None);
        assert_eq!(frame.content, marked);

        f.set(ROOM, true).await.unwrap();
        assert_eq!(f.upstream().1, 1, "already marked: no second write");

        f.set(ROOM, false).await.unwrap();
        assert_eq!(f.upstream(), (Some(start.clone()), 2));
        assert_eq!(f.local().await, Some(start));
        f.set(ROOM, false).await.unwrap();
        assert_eq!(f.upstream().1, 2, "already unmarked: no write");
        f.store.delete_account_row(f.account_id).await.unwrap();
    }

    /// Without the account's lock both edits read the same map, and the
    /// second write drops the first room.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn overlapping_edits_to_two_rooms_both_land() {
        let f = Fixture::new(None, &["@alice:localhost".into()]).await;
        let (first, second) = tokio::join!(f.set(ROOM, true), f.set(OTHER, true));
        first.unwrap();
        second.unwrap();
        let (content, writes) = f.upstream();
        assert_eq!(writes, 2);
        let content = content.unwrap();
        let rooms = content["@alice:localhost"].as_array().unwrap();
        assert_eq!(rooms.len(), 2, "{rooms:?}");
        assert_eq!(f.local().await, Some(content));
        f.store.delete_account_row(f.account_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_room_with_nobody_else_is_listed_under_the_account_itself() {
        let f = Fixture::new(None, &[]).await;
        f.set(ROOM, true).await.unwrap();
        assert_eq!(f.upstream().0, Some(json!({ ME: [ROOM] })));
        f.store.delete_account_row(f.account_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_large_or_unknown_room_is_refused_without_a_write() {
        let others: Vec<String> = (0..101).map(|n| format!("@user{n}:localhost")).collect();
        let f = Fixture::new(None, &others).await;
        let err = f.set(ROOM, true).await.unwrap_err();
        assert!(matches!(err, GatewayError::Invalid(_)), "{err:?}");
        let err = f.set("!elsewhere:localhost", true).await.unwrap_err();
        assert!(matches!(err, GatewayError::RoomNotFound(_)), "{err:?}");
        assert_eq!(f.upstream(), (None, 0));
        f.store.delete_account_row(f.account_id).await.unwrap();
    }
}

/// Marking a room read unopened (ADR 0153) through a real [`SdkGateway`],
/// against a stand-in homeserver that serves one sync and records the receipts.
#[cfg(test)]
mod mark_room_read_tests {
    use std::sync::{Arc, Mutex};

    use axon_store::NewEvent;
    use axum::body::Bytes;
    use axum::http::{StatusCode, Uri};
    use axum::response::IntoResponse;
    use axum::{Json, Router};
    use matrix_sdk::config::SyncSettings;
    use serde_json::{json, Value};

    use super::disowned_room_tests::{gateway_around, gateway_for, restore_session, serve};
    use super::*;

    const ROOM: &str = "!unread:localhost";
    const BOB: &str = "@bob:localhost";

    /// Joins [`ROOM`], syncs `timeline` in it once, and accepts read markers.
    fn homeserver(timeline: Vec<Value>, receipts: Arc<Mutex<Vec<Value>>>) -> Router {
        Router::new().fallback(move |uri: Uri, body: Bytes| {
            let receipts = receipts.clone();
            let timeline = timeline.clone();
            async move {
                let path = uri.path();
                if path.ends_with("/read_markers") {
                    let body = serde_json::from_slice(&body).expect("receipt body");
                    receipts.lock().unwrap().push(body);
                    Json(json!({})).into_response()
                } else if path.ends_with("/sync") {
                    Json(json!({
                        "next_batch": "1",
                        "rooms": { "join": { ROOM: { "timeline": { "events": timeline } } } },
                    }))
                    .into_response()
                } else {
                    let error = json!({ "errcode": "M_NOT_FOUND", "error": "absent" });
                    (StatusCode::NOT_FOUND, Json(error)).into_response()
                }
            }
        })
    }

    fn message(id: &str, origin_ts: i64) -> Value {
        json!({
            "type": "m.room.message", "event_id": id, "sender": BOB,
            "origin_server_ts": origin_ts,
            "content": { "msgtype": "m.text", "body": "hi" },
        })
    }

    async fn new_account() -> Uuid {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 2).await.expect("connect + migrate");
        let user = format!("@unread-{}:localhost", Uuid::new_v4());
        let account = store.upsert_account(&user, "http://hs").await.unwrap();
        account.account_id
    }

    /// Store a message in [`ROOM`], as sync would have.
    async fn store_message(gateway: &SdkGateway, account_id: Uuid, event_id: &str) {
        let raw = message(event_id, 5);
        let event = NewEvent {
            event_id,
            room_id: ROOM,
            account_id,
            sender: BOB,
            origin_ts: 5,
            event_type: "m.room.message",
            content: Some(raw["content"].clone()),
            raw_event: raw,
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: Some("hi"),
        };
        gateway.store.upsert_event(&event).await.unwrap();
    }

    /// A gateway for a new account that has synced `timeline`, and its receipts.
    async fn synced(timeline: Vec<Value>) -> (SdkGateway, Uuid, Arc<Mutex<Vec<Value>>>) {
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let events = timeline.len();
        let addr = serve(homeserver(timeline, receipts.clone())).await;
        let account_id = new_account().await;
        let (gateway, manager) = gateway_for(addr, account_id).await;
        let client = manager.cached(account_id).expect("injected client");
        assert!(client.event_cache().is_some());
        sync_into_cache(&client, events).await;
        (gateway, account_id, receipts)
    }

    /// Sync [`ROOM`] and its `events` events once.
    async fn sync_into_cache(client: &Client, events: usize) {
        client.sync_once(SyncSettings::default()).await.unwrap();
        let room = client.get_room(&RoomId::parse(ROOM).unwrap()).unwrap();
        // The cache takes the sync's events in a task of its own.
        tokio::time::timeout(Duration::from_secs(10), async {
            while events > 0 && newest_cached_event(&room).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the synced events reach the event cache");
    }

    fn both_receipts(event_id: &str) -> Value {
        json!({ "m.fully_read": event_id, "m.read": event_id })
    }

    /// The last delivered event is a hidden kind and stamped older than the
    /// message before it. The room list's `last_event_id` names neither fact,
    /// and a receipt on the message would leave the event unread.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_receipt_names_the_last_delivered_event_whatever_it_is() {
        let topic = json!({
            "type": "m.room.topic", "state_key": "", "event_id": "$topic", "sender": BOB,
            "origin_server_ts": 1, "content": { "topic": "new" },
        });
        let timeline = vec![message("$first", 10), message("$second", 20), topic];
        let (gateway, account_id, receipts) = synced(timeline).await;

        let named = gateway.mark_room_read(account_id, ROOM).await.unwrap();

        assert_eq!(named, "$topic");
        assert_eq!(*receipts.lock().unwrap(), vec![both_receipts("$topic")]);
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_room_matrix_sdk_has_no_events_for_uses_the_last_stored_one() {
        let (gateway, account_id, receipts) = synced(vec![]).await;
        // Nothing anywhere to name.
        let refused = gateway.mark_room_read(account_id, ROOM).await;
        assert!(matches!(refused, Err(GatewayError::NoEvents(_))));
        assert!(receipts.lock().unwrap().is_empty());

        store_message(&gateway, account_id, "$stored").await;

        let named = gateway.mark_room_read(account_id, ROOM).await.unwrap();

        assert_eq!(named, "$stored");
        assert_eq!(*receipts.lock().unwrap(), vec![both_receipts("$stored")]);
    }

    /// The account is connected, so this is not the retryable `NotConnected`
    /// that `From<SyncError>` makes of a store error.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_failed_read_of_the_stored_events_is_an_internal_error() {
        let (gateway, account_id, receipts) = synced(vec![]).await;
        gateway.store.read_pool().close().await;

        let failed = gateway.mark_room_read(account_id, ROOM).await;

        assert!(
            matches!(failed, Err(GatewayError::Internal(_))),
            "{failed:?}"
        );
        assert!(receipts.lock().unwrap().is_empty());
    }

    /// The stored event may be older than what the unread count covers, and a
    /// receipt on it would report the room read while the badge stays.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_unreadable_event_cache_fails_the_room_and_names_no_stored_event() {
        let receipts = Arc::new(Mutex::new(Vec::new()));
        let timeline = vec![message("$cached", 10)];
        let addr = serve(homeserver(timeline, receipts.clone())).await;
        let account_id = new_account().await;
        // On disk, because closing the SDK's in-memory store does nothing.
        let dir = tempfile::tempdir().unwrap();
        let client = Client::builder()
            .homeserver_url(format!("http://{addr}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .sqlite_store_with_config_and_cache_path(
                matrix_sdk::SqliteStoreConfig::new(dir.path()),
                None::<&std::path::Path>,
            )
            .build()
            .await
            .unwrap();
        restore_session(&client).await;
        sync_into_cache(&client, 1).await;
        client.event_cache_store().close().await.unwrap();
        let (gateway, _manager) = gateway_around(client, account_id).await;
        store_message(&gateway, account_id, "$stored").await;

        let failed = gateway.mark_room_read(account_id, ROOM).await;

        assert!(
            matches!(failed, Err(GatewayError::Internal(_))),
            "{failed:?}"
        );
        assert!(receipts.lock().unwrap().is_empty());
    }
}
