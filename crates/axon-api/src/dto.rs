//! Wire DTOs for the read API, mapped from `axon-store` row types.
//!
//! The store rows (`RoomSummary`, `TimelineRow`) are store-internal and don't
//! derive `Serialize`; these are the public JSON shapes, owned by the API layer.

use std::collections::{BTreeMap, HashMap};

use axon_core::{
    AccountNotificationSettings, AccountNotificationSettingsChange, CreateRoomRequest,
    DefaultNotificationMode, KeywordChange, MatrixProfile, NewKeyword, NotificationDefaultsChange,
    PowerLevelChanges, PublicRoomSummary, PublicRoomsPage, ResolvedPowerLevels, ResolvedUserLevel,
    RoomNotificationMode, RoomNotificationSetting, RoomNotificationState, RoomPreset,
};
use axon_store::{
    Account, AccountState, DeviceStateRow, ReactionTally, RoomInvite, RoomSummary,
    RoomTag as StoreRoomTag, SpaceChildRow, SpaceHierarchyRow, SpaceParentRow, ThreadSummary,
    TimelineRow,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

/// Allow-listed bundled preview input; arbitrary event/OG/image fields are
/// rejected. Matched HTTP(S) URL must occur as a complete link in body/caption,
/// contain no credentials, and not duplicate another preview's destination.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkPreviewRequest {
    pub matched_url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_name: Option<String>,
    /// Account-owned staged image upload; PNG/JPEG/WebP only, <=2 MiB and
    /// <=4,000,000 decoded pixels. Type/dimensions come from verified bytes.
    /// No external URL or preexisting MXC is accepted. Encrypts automatically
    /// in encrypted rooms. A failed send releases the staged upload for retry;
    /// a lost response remains uncertain and must not be blindly replayed.
    pub image_upload_id: Option<Uuid>,
}

impl LinkPreviewRequest {
    pub(crate) fn metadata(&self) -> axon_core::link_preview::PreviewMetadata {
        axon_core::link_preview::PreviewMetadata {
            matched_url: self.matched_url.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            site_name: self.site_name.clone(),
        }
    }
}

/// An entry of an edit's `url_previews` (ADR 0132 section 8): a new preview,
/// in the send shape, or `{"matched_url": …, "keep": true}` to copy the
/// message's current preview for that link, image included, without uploading
/// anything.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(untagged)]
pub enum EditPreviewRequest {
    Keep(KeepPreviewRequest),
    New(LinkPreviewRequest),
}

/// Dispatches on the `keep` key rather than trying each variant, so a
/// malformed entry gets that shape's own error (an unknown field, a wrong
/// type) instead of serde's generic "did not match any variant".
impl<'de> Deserialize<'de> for EditPreviewRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let entry = if value.get("keep").is_some() {
            KeepPreviewRequest::deserialize(value).map(Self::Keep)
        } else {
            LinkPreviewRequest::deserialize(value).map(Self::New)
        };
        entry.map_err(serde::de::Error::custom)
    }
}

/// Keep the message's current preview for `matched_url`. A link whose current
/// preview fails the server's checks is left out; a link the message has no
/// preview for at all, because another device's edit removed it, is
/// `409 previews_changed`.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeepPreviewRequest {
    pub matched_url: String,
    /// Must be `true`.
    pub keep: bool,
}

fn deserialize_previews<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error> {
    struct Bounded<T>(Vec<T>);
    impl<'de, T: Deserialize<'de>> Deserialize<'de> for Bounded<T> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor<T>(std::marker::PhantomData<T>);
            impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
                type Value = Bounded<T>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("at most eight URL previews")
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut values = Vec::with_capacity(axon_core::link_preview::MAX_PREVIEWS);
                    while let Some(value) = seq.next_element()? {
                        if values.len() == axon_core::link_preview::MAX_PREVIEWS {
                            return Err(serde::de::Error::custom("at most eight URL previews"));
                        }
                        values.push(value);
                    }
                    Ok(Bounded(values))
                }
            }
            deserializer.deserialize_seq(Visitor(std::marker::PhantomData))
        }
    }
    Option::<Bounded<T>>::deserialize(deserializer).map(|value| value.map(|v| v.0))
}

/// Calling this endpoint is explicit consent to disclose the URL to the
/// selected account's homeserver. No generation occurs on share arrival.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GeneratePreviewRequest {
    pub url: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewGenerationStatus {
    Ready,
    Unsupported,
    Disabled,
    Timeout,
    Unavailable,
    Busy,
    NoMetadata,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewThumbnailStatus {
    Ready,
    Absent,
    Unavailable,
}

/// Binary raster response; this schema describes bytes rather than a JSON array.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct PreviewThumbnailBytes(pub Vec<u8>);

/// Nonfatal generation outcomes retain the caller's original draft/link.
/// `preview` is directly usable as one entry in the settled send contract.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct GeneratedPreviewDto {
    /// Busy is transient per-account capacity or homeserver rate limiting.
    /// Disabled requires an explicitly false homeserver preview capability.
    pub status: PreviewGenerationStatus,
    pub preview: Option<LinkPreviewRequest>,
    pub thumbnail_status: PreviewThumbnailStatus,
    /// Server staging expiry, independent of the local share's retention.
    /// Download the authenticated thumbnail before declaring local recovery.
    pub image_expires_at: Option<String>,
}
impl GeneratedPreviewDto {
    pub fn fallback(status: PreviewGenerationStatus) -> Self {
        Self {
            status,
            preview: None,
            thumbnail_status: PreviewThumbnailStatus::Absent,
            image_expires_at: None,
        }
    }
}

/// A room in the cross-account list (`GET /v1/rooms`). Identity is
/// `(account_id, room_id)` — a room joined by two accounts appears twice.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomDto {
    /// Axon account this room belongs to.
    pub account_id: Uuid,
    /// Matrix user ID for this Axon account.
    pub account_user_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// Room name (`m.room.name`), if set.
    pub name: Option<String>,
    /// Room topic (`m.room.topic`), if set.
    pub topic: Option<String>,
    /// Avatar `mxc://` URI (`m.room.avatar`), if set.
    pub avatar_url: Option<String>,
    /// Canonical alias (`m.room.canonical_alias`), if set.
    pub canonical_alias: Option<String>,
    /// The room's `m.room.create` `type`, if any (for example `m.space`).
    pub room_type: Option<String>,
    /// The room's display name as Matrix clients calculate it (ADR 0118):
    /// `m.room.name`, else the canonical alias, else a name built from the
    /// room's other members, such as `Alice, Bob` or `Empty Room (was Alice)`.
    /// Computed by matrix-rust-sdk and cached by Axon; `null` until the sync
    /// engine has stored a value. `name` and `canonical_alias` update first
    /// when state changes, so titles should prefer them, then this.
    pub display_name: Option<String>,
    /// `origin_server_ts` of the most recent content-bearing event (a real
    /// message, not a membership/state/redaction/reaction event), in
    /// milliseconds — the sort key. Falls back to the room's most recent
    /// event of any type when it has no content-bearing event yet.
    pub last_activity_ts: i64,
    /// The most recent content-bearing event's id, if the room has any
    /// events (with the same any-type fallback as `last_activity_ts`).
    pub last_event_id: Option<String>,
    /// SDK-derived unread notification count (issue #313, ADR 0070). This is
    /// matrix-sdk's client-side read-receipt-derived
    /// `Room::num_unread_notifications()` value, cached by Axon so a fresh
    /// client load can show a real number without first observing a live event
    /// this session. `0` until the sync engine has captured a value for this
    /// room. Reactions, poll votes and redactions never count, whatever the
    /// push rules say, so this can be lower than another client's count
    /// (issue #1639).
    pub notification_count: i64,
    /// SDK-derived highlight count (issue #313, ADR 0070), from
    /// `Room::num_unread_mentions()`. It leaves out the same events as
    /// `notification_count`.
    pub highlight_count: i64,
    /// SDK-derived unread message count, from matrix-sdk's client-side,
    /// read-receipt-derived `Room::num_unread_messages()`: messages, stickers,
    /// polls and still-encrypted events from others after the account's read
    /// receipt (not reactions, edits or redacted events), counted whether or
    /// not the push rules let them notify. A muted room with new messages has
    /// this above `0` while `notification_count` stays `0`, so a client can
    /// mark the room as having new activity without badging it. `0` until the
    /// sync engine has captured a value for this room. Always sent, but
    /// optional in the schema because a server older than this field omits
    /// it (issue #1310).
    #[schema(required = false)]
    pub unread_message_count: i64,
    /// This account's `m.tag` entries on the room (ADR 0103). Omitted when
    /// empty so untagged rooms do not grow the already-large list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schema(required = false)]
    pub tags: Vec<RoomTag>,
    /// Whether this room appears in the account's global `m.direct` map
    /// (ADR 0103 / ADR 0055 Tier 1).
    pub is_direct: bool,
    /// The room's own notification setting, or `default` (ADR 0145 § 1): the
    /// `mode` that `GET …/rooms/{room_id}/notification-mode` returns, cached
    /// for the list. `null` until the sync engine has captured the room, and
    /// absent from a server older than this field. A change reaches the list
    /// just before `notification_settings.changed` is sent.
    pub notification_mode: Option<RoomNotificationSettingDto>,
    /// The mode in force, like that route's `effective_mode`. Also `null` for
    /// a room on `default` while the server does not know whether the room is
    /// encrypted and the account's defaults differ on that; the route asks
    /// the homeserver instead.
    pub effective_notification_mode: Option<NotificationModeDto>,
}

/// `GET /v1/rooms`: the room list, in full or as a delta (ADR 0134).
///
/// `data` keeps its meaning from before the delta existed, the listed rooms,
/// so a client that ignores the other fields still reads a full list. The
/// other fields sit beside `data` rather than inside it for that reason.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomListResponse {
    /// Rooms, newest activity first. With `full: true`, every listed room.
    /// With `full: false`, only the listed rooms that changed since `since`.
    pub data: Vec<RoomDto>,
    /// `true`: `data` is the whole list; replace what you hold. `false`:
    /// `data` and `removed` are a delta since the `since` cursor; merge them
    /// into what you hold. A read without `since` is always full, and one with
    /// `since` may still be.
    pub full: bool,
    /// Rooms that were listed and no longer are (left, upgraded, or their
    /// account no longer active), when `full` is `false`. Always empty when
    /// `full` is `true`. A room removed outright, such as by a purge or by
    /// deleting its account, is not named here;
    /// `total` is how a client notices it. May name a room the client does
    /// not hold; ignore those.
    pub removed: Vec<RoomRefDto>,
    /// How many rooms the list holds at this read, in this request's
    /// `account_id` scope. After merging a delta, a client holding a different
    /// number of rooms for that scope has missed a removal and should read in
    /// full.
    pub total: u64,
    /// Opaque cursor for this read. Pass it as `since` on the next read in the
    /// same `account_id` scope to get only what changed; in another scope it
    /// is answered in full.
    pub cursor: String,
}

/// A room named by its identity in the list: `(account_id, room_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize, ToSchema)]
pub struct RoomRefDto {
    /// Axon account the room belongs to.
    pub account_id: Uuid,
    /// Matrix room ID.
    pub room_id: String,
}

/// Body of `POST /v1/rooms/previews`: the rooms whose previews to read.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RoomPreviewsRequest {
    /// The rooms, at most 50. Repeats are answered once.
    #[schema(max_items = 50)]
    pub rooms: Vec<RoomRefDto>,
}

/// One room's latest message, as its room-list row previews it
/// (`POST /v1/rooms/previews`).
///
/// It is the newest non-state, unredacted `m.room.message` with a non-blank
/// body among the newest 150 events the room's timeline shows, after edits.
/// That is not always the room list's `last_event_id`, which can name an
/// event with nothing to show.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomPreviewDto {
    /// Axon account the room belongs to.
    pub account_id: Uuid,
    /// Matrix room ID.
    pub room_id: String,
    /// The message shown.
    pub event_id: String,
    /// The message's sender.
    pub sender: String,
    /// The sender's display name in this room, from their current
    /// `m.room.member` state. `null` when they have none; fall back to the
    /// user id as the member list does.
    pub sender_display_name: Option<String>,
    /// When the message was sent: Unix milliseconds.
    pub origin_ts: i64,
    /// `content.msgtype` after the latest edit (`m.text`, `m.image`, …).
    pub msgtype: Option<String>,
    /// The plain-text `body` after the latest edit, at most 500 characters.
    pub body: String,
    /// `true` when `body` was cut to fit.
    pub truncated: bool,
}

impl From<axon_store::RoomPreview> for RoomPreviewDto {
    fn from(p: axon_store::RoomPreview) -> Self {
        RoomPreviewDto {
            account_id: p.account_id,
            room_id: p.room_id,
            event_id: p.event_id,
            sender: p.sender,
            sender_display_name: p.sender_display_name,
            origin_ts: p.origin_ts,
            msgtype: p.msgtype,
            body: p.body,
            truncated: p.truncated,
        }
    }
}

/// One tag on a room (`GET /v1/rooms`, ADR 0103). `name` is the Matrix wire
/// form (`m.favourite`, `m.lowpriority`, `u.work`, …); `order` is the
/// optional sort key in `[0, 1]`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RoomTag {
    /// Matrix tag name.
    pub name: String,
    /// Optional sort order among this account's rooms with this tag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<f64>,
}

impl From<StoreRoomTag> for RoomTag {
    fn from(tag: StoreRoomTag) -> Self {
        RoomTag {
            name: tag.name,
            order: tag.order,
        }
    }
}

impl From<RoomSummary> for RoomDto {
    fn from(r: RoomSummary) -> Self {
        RoomDto {
            account_id: r.account_id,
            account_user_id: r.account_user_id,
            room_id: r.room_id,
            name: r.name,
            topic: r.topic,
            avatar_url: r.avatar_url,
            canonical_alias: r.canonical_alias,
            room_type: r.room_type,
            display_name: r.display_name,
            last_activity_ts: r.last_activity_ts,
            last_event_id: r.last_event_id,
            notification_count: r.notification_count,
            highlight_count: r.highlight_count,
            unread_message_count: r.unread_message_count,
            tags: r.tags.into_iter().map(RoomTag::from).collect(),
            is_direct: r.is_direct,
            notification_mode: r.notification.map(|modes| modes.setting.into()),
            effective_notification_mode: r
                .notification
                .and_then(|modes| modes.effective)
                .map(NotificationModeDto::from),
        }
    }
}

/// A pending room invite (`GET /v1/invites`, ADR 0091). Identity is
/// `(account_id, room_id)` — the same room invited to two accounts appears
/// twice. Accept is `POST …/rooms/join`; reject is `POST …/rooms/{id}/leave`.
#[derive(Debug, Serialize, ToSchema)]
pub struct InviteDto {
    /// Axon account this invite belongs to.
    pub account_id: Uuid,
    /// Matrix user ID for this Axon account.
    pub account_user_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// Room name from stripped invite state, if set.
    pub name: Option<String>,
    /// Avatar `mxc://` URI, if set.
    pub avatar_url: Option<String>,
    /// Room topic, if set.
    pub topic: Option<String>,
    /// Canonical alias, if set.
    pub canonical_alias: Option<String>,
    /// The room's `m.room.create` `type`, if any (for example `m.space`).
    pub room_type: Option<String>,
    /// Matrix user ID of who sent the invite.
    pub inviter_user_id: String,
    /// Inviter display name from stripped member state, if known.
    pub inviter_display_name: Option<String>,
    /// Whether this invite is a direct message.
    pub is_direct: bool,
    /// Whether stripped state advertised `m.room.encryption`.
    pub encrypted: bool,
    /// When Axon first persisted this invite, RFC 3339. Not the Matrix
    /// origin timestamp (stripped state usually has none).
    pub invited_at: String,
}

impl From<RoomInvite> for InviteDto {
    fn from(invite: RoomInvite) -> Self {
        InviteDto {
            account_id: invite.account_id,
            account_user_id: invite.account_user_id,
            room_id: invite.room_id,
            name: invite.name,
            avatar_url: invite.avatar_url,
            topic: invite.topic,
            canonical_alias: invite.canonical_alias,
            room_type: invite.room_type,
            inviter_user_id: invite.inviter_user_id,
            inviter_display_name: invite.inviter_display_name,
            is_direct: invite.is_direct,
            encrypted: invite.encrypted,
            invited_at: invite.invited_at.to_rfc3339(),
        }
    }
}

/// A single timeline event — used both as a timeline element and as the
/// single-event payload. `content`/`body` are `null` for UTDs and for redacted
/// events; `redacted` is the convenience flag derived from `redaction_event_id`.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventDto {
    /// Axon account this event belongs to.
    pub account_id: Uuid,
    /// Matrix event ID.
    pub event_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// Matrix user ID of the sender.
    pub sender: String,
    /// Matrix state key for state events. `null` for message-like events.
    pub state_key: Option<String>,
    /// The `unsigned.prev_content` of a state event — the state content this
    /// event replaced, e.g. the previous `m.room.member` membership/displayname
    /// (issue #31). A client needs this to tell a real join (`membership`
    /// transitions to `"join"` from something else) apart from a displayname or
    /// avatar change (`membership` stays `"join"`), since both arrive as
    /// `m.room.member` events with `content.membership: "join"`. `null` for
    /// message-like events and for state events with no prior state.
    #[schema(value_type = Option<Object>)]
    pub prev_content: Option<Value>,
    /// Where this event falls in **arrival order**, the order in which the
    /// homeserver delivered the room's events, independent of `origin_ts`. An
    /// event that Axon backfilled from history sits before the newer events it
    /// already held, not where it was stored.
    ///
    /// Every read surface sorts by `origin_ts` (display order), and the two
    /// disagree whenever a homeserver delivers an event stamped earlier than
    /// events already held — routinely, for a bridge backfilling a conversation
    /// into a freshly created portal. A Matrix read receipt is interpreted in
    /// arrival order, so a client marking a room read must name the event with
    /// the greatest `arrival_order` **among the events it has actually
    /// displayed**, not the last one in display order (ADR 0089).
    ///
    /// Comparable only within one room of one account, and only for ordering —
    /// the values are not contiguous and carry no other meaning. They are never
    /// negative. Backfilled events can share one, which leaves their order
    /// unknown.
    pub arrival_order: i64,
    /// `origin_server_ts` in milliseconds.
    pub origin_ts: i64,
    /// Matrix event type, e.g. `m.room.message`.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Decrypted `content` JSON. `null` for UTDs and redacted events.
    #[schema(value_type = Option<Object>)]
    pub content: Option<Value>,
    /// Plaintext body. `null` when absent or masked by redaction.
    pub body: Option<String>,
    /// The event's `m.relates_to` object, if any.
    #[schema(value_type = Option<Object>)]
    pub relates_to: Option<Value>,
    /// `true` when this event has been redacted (content/body masked).
    pub redacted: bool,
    /// The `event_id` of the redaction that masked this event, if redacted.
    /// When several redactions match, the one that arrived last.
    pub redaction_event_id: Option<String>,
    /// The arrival order of the redaction named by `redaction_event_id`, on the
    /// same scale as `arrival_order`. Set exactly when `redaction_event_id` is
    /// set; when several redactions match, it is the one that arrived last.
    /// Timeline reads never return a redaction as an event of its own, so this
    /// is the only place its position appears. See ADR 0089 for when a client
    /// may name it in a read receipt.
    pub redaction_arrival_order: Option<i64>,
    /// Sender-device trust snapshot at decrypt time (M7c): `verified`,
    /// `unverified`, `unknown`, `verification_violation`, or
    /// `mismatched_sender` (the Megolm session belongs to a user other than
    /// `sender`, as in a bridged room). `null` for unencrypted events and rows
    /// with no recorded verdict (e.g. a UTD not yet re-decrypted). Treat an
    /// unrecognized value as `unverified`. This is the at-receipt snapshot; the
    /// sender's *current* trust is available from the per-event verification
    /// bundle.
    pub sender_trust: Option<String>,
    /// Why this event could not be decrypted (ADR 0136 decision 2). Set only
    /// on an event without content that is not redacted, and only once Axon has
    /// recorded a reason: `null` for a decrypted, unencrypted or redacted
    /// event. A UTD stored before reasons were kept also reads `null` until
    /// something retries it: a room key or withheld notice for its session, or
    /// an explicit re-decryption. A restart does not.
    ///
    /// On a `/v1/ws` `timeline.event` frame for an `m.room.encrypted` event,
    /// `null` usually means the ingest path's local retry decrypted it after
    /// all: re-read the event for its content rather than showing "unable to
    /// decrypt".
    pub utd_reason: Option<UtdReasonDto>,
    /// Room key exclusions recorded by Axon when it sent this encrypted event.
    /// Omitted when there is no recorded positive decision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_key_withheld: Option<RoomKeyWithheldDto>,
    /// Relation aggregation (M8): `true` when at least one valid `m.replace` edit
    /// targets this event, in which case `content`/`body` above are already the
    /// latest edited values (the standalone edit events are stripped from the
    /// timeline). Always `false` on the `/v1/ws` live stream, whose frames are raw
    /// pre-aggregation events — the read API is the authoritative resolved view.
    pub edited: bool,
    /// Number of valid edits targeting this event (M8); `0` when unedited.
    pub edit_count: i64,
    /// `origin_server_ts` of the winning (latest) edit in milliseconds (M8), or
    /// `null` when unedited or redacted.
    pub latest_edit_ts: Option<i64>,
    /// Per-emoji reaction tally (M8), keyed by reaction key:
    /// `{ "👍": { "count": 2, "senders": [...], "me": true, "my_event_ids": [...] } }`,
    /// resolved over this event's reactions regardless of pagination (the store
    /// hard-caps a pathological event at the oldest 1000 distinct `(sender, key)`
    /// pairs). `null` when the event has no reactions and on the raw `/v1/ws` live
    /// stream.
    /// Typed so generated clients can model the tally shape (each value is a
    /// [`ReactionDto`]) rather than an opaque object.
    pub reactions: Option<BTreeMap<String, ReactionDto>>,
    /// The poll this event starts, or the poll it ends (ADR 0155). Omitted on
    /// every other event, on the raw `/v1/ws` live stream, and when the poll's
    /// start is redacted, missing or not decrypted.
    ///
    /// On a poll end, show the event only when `poll.end_event_id` is this
    /// event: anyone can send an end, and only that one closed the poll. Never
    /// show an end's own `content` as text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<PollDto>,
    /// Whether this event matched a push rule that notifies, evaluated when it
    /// arrived: the test a remote push for it must pass. Set only on
    /// `/v1/ws` `timeline.event` frames, and omitted everywhere else. A client
    /// that posts its own notifications must not post one for an event that
    /// says `false`. `true` does not mean the event is unread: that is
    /// `unread_counts.changed`. Absent on a frame from an older server.
    ///
    /// Ignore it on an `m.room.encrypted` frame, where it answers for the
    /// encrypted event and not for the message inside. That message can still
    /// match a rule, and raise the unread count, once it is decrypted.
    /// `timeline.event_decrypted` does not send a new answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notifies: Option<bool>,
}

/// A poll with its votes counted (ADR 0155).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PollDto {
    /// The poll's start event, which votes and ends refer to.
    pub event_id: String,
    /// The question as plain text, after the latest edit.
    pub question: String,
    /// The answers, in order. At most 20.
    pub answers: Vec<PollAnswerDto>,
    /// Whether results show while the poll is open.
    pub kind: PollKindDto,
    /// How many answers one person may pick, at least 1.
    pub max_selections: u64,
    /// The answer IDs this account's user has picked. Empty without a vote.
    pub my_answers: Vec<String>,
    /// How many people have a vote that counts. Sent for every poll.
    pub voter_count: u64,
    /// When the poll closed, in milliseconds since the Unix epoch. Omitted while
    /// it is open. A closed poll opens again if its end is redacted, or if the
    /// moderator who ended someone else's poll loses the power to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    /// The event that closed the poll. Omitted while it is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_event_id: Option<String>,
    /// The root of the thread the poll was started in, if any. Its closing row
    /// belongs in that thread and not in the room's main view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_root: Option<String>,
    /// Events that refer to this poll and cannot be decrypted. They may be
    /// votes, so above zero the results may be incomplete.
    pub undecryptable_count: i64,
}

/// When a poll shows its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PollKindDto {
    /// While it is open.
    Disclosed,
    /// Only once it is closed. This hides the counts and not the votes, which
    /// are ordinary events that anyone in the room can read.
    Undisclosed,
}

/// One answer of a [`PollDto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PollAnswerDto {
    /// The ID a vote names.
    pub id: String,
    /// The answer as plain text.
    pub text: String,
    /// Votes for this answer. Omitted while an undisclosed poll is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Matrix user IDs of those who voted for it, sorted, at most 1000. Only
    /// from `GET …/events/{event_id}/poll`, and only for a disclosed poll.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voters: Option<Vec<String>>,
}

impl From<axon_store::Poll> for PollDto {
    fn from(poll: axon_store::Poll) -> Self {
        PollDto {
            event_id: poll.event_id,
            question: poll.question,
            answers: poll
                .answers
                .into_iter()
                .map(|answer| PollAnswerDto {
                    id: answer.id,
                    text: answer.text,
                    count: answer.count,
                    voters: answer.voters,
                })
                .collect(),
            kind: if poll.disclosed {
                PollKindDto::Disclosed
            } else {
                PollKindDto::Undisclosed
            },
            max_selections: poll.max_selections,
            my_answers: poll.my_answers,
            voter_count: poll.voter_count,
            closed_at: poll.closed_at,
            end_event_id: poll.end_event_id,
            thread_root: poll.thread_root,
            undecryptable_count: poll.undecryptable_count,
        }
    }
}

impl From<axon_core::LiveEvent> for EventDto {
    /// Map a live-bus [`LiveEvent`](axon_core::LiveEvent) into the wire DTO — the
    /// `/v1/ws` payload shape matches the read API's. A freshly synced event is
    /// never already-redacted (a redaction arrives as its own later event), so
    /// the redaction fields are always unset here.
    fn from(e: axon_core::LiveEvent) -> Self {
        EventDto {
            account_id: e.account_id,
            event_id: e.event_id,
            room_id: e.room_id,
            sender: e.sender,
            state_key: e.state_key,
            prev_content: e.prev_content,
            arrival_order: e.arrival_order,
            origin_ts: e.origin_ts,
            r#type: e.event_type,
            content: e.content,
            body: e.body,
            relates_to: e.relates_to,
            redacted: false,
            redaction_event_id: None,
            redaction_arrival_order: None,
            sender_trust: e.sender_trust,
            utd_reason: e.utd_reason.map(UtdReasonDto::from),
            room_key_withheld: None,
            // A live frame is a raw, pre-aggregation event: edits/reactions arrive
            // as their own later events and are resolved by the read API, not here.
            edited: false,
            edit_count: 0,
            latest_edit_ts: None,
            reactions: None,
            // Built without reading the store; a `poll.changed` frame follows.
            poll: None,
            notifies: Some(e.notifies),
        }
    }
}

/// Where a [`LinkedEventDto`] was read from.
#[derive(Debug, Clone, Copy, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkedEventSourceDto {
    /// Axon's store, which held the event for this account.
    Store,
    /// The account's homeserver. Not stored by Axon.
    Homeserver,
}

/// One linked event, as a Matrix-link card shows it (ADR 0138 section 3): its
/// latest valid edit applied and its redaction masked, as the timeline shows
/// it. Deliberately not an [`EventDto`]: an event read from the homeserver has
/// no arrival order or reactions.
#[derive(Debug, Serialize, ToSchema, PartialEq)]
pub struct LinkedEventDto {
    /// Matrix event ID.
    pub event_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// Matrix user ID of the sender.
    pub sender: String,
    /// `origin_server_ts` in milliseconds.
    pub origin_ts: i64,
    /// Matrix event type, e.g. `m.room.message`. `m.room.encrypted` for an
    /// event that could not be decrypted.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Decrypted `content`, the latest valid edit's when `edited`. `null` for
    /// an event that could not be decrypted and for a redacted one.
    #[schema(value_type = Option<Object>)]
    pub content: Option<Value>,
    /// Plaintext body. `null` when absent or masked by redaction.
    pub body: Option<String>,
    /// The event's own `m.relates_to` object, if any (a thread reply's
    /// `m.thread`, say). An edit does not change it.
    #[schema(value_type = Option<Object>)]
    pub relates_to: Option<Value>,
    /// `true` when the event has been redacted; `content` and `body` are then
    /// `null`.
    pub redacted: bool,
    /// `true` when a valid edit was applied. An event read from the homeserver
    /// is shown edited only when the homeserver bundled its latest edit
    /// (Matrix 1.7, MSC3925).
    pub edited: bool,
    /// The sender-trust verdict, with the values and meaning it has on
    /// [`EventDto`], and the applied edit's when `edited`. `null` for an
    /// unencrypted event, one that could not be decrypted, and a redacted one.
    pub sender_trust: Option<String>,
    /// True when the original or its applied edit has a mismatched sender.
    /// Independent of the displayed edit's `sender_trust`. False for masked
    /// content. Older servers omit this field.
    #[schema(required = false)]
    pub sender_mismatch: bool,
    /// Where the event was read from.
    pub source: LinkedEventSourceDto,
    /// The poll this event starts or ends, as on [`EventDto`]. Omitted for an
    /// event read from the homeserver. A poll end without it has nothing to show.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll: Option<PollDto>,
}

impl LinkedEventDto {
    /// Builds a stored card using the applied edit's body and trust verdict
    /// even if either is absent. A mismatch on either event can warn the reader.
    pub fn from_row(linked: axon_store::LinkedEventRow) -> Self {
        let row = linked.timeline;
        let redacted = row.redaction_event_id.is_some();
        let sender_mismatch = !redacted
            && row.content.is_some()
            && axon_core::matrix_link::sender_mismatch(
                row.sender_trust.as_deref(),
                linked.edit_sender_trust.as_deref(),
            );
        LinkedEventDto {
            event_id: row.event_id,
            room_id: row.room_id,
            sender: row.sender,
            origin_ts: row.origin_ts,
            r#type: row.event_type,
            content: row.content,
            body: row.decrypted_body_text,
            relates_to: row.relates_to,
            redacted,
            edited: row.edited,
            sender_trust: if redacted {
                None
            } else if row.edited {
                linked.edit_sender_trust
            } else {
                row.sender_trust
            },
            sender_mismatch,
            source: LinkedEventSourceDto::Store,
            poll: row.poll.map(PollDto::from),
        }
    }

    /// An event read from the homeserver.
    pub fn from_fetched(event: crate::linked_events::FetchedEvent) -> Self {
        LinkedEventDto {
            event_id: event.event_id,
            room_id: event.room_id,
            sender: event.sender,
            origin_ts: event.origin_ts,
            r#type: event.event_type,
            content: event.content,
            body: event.body,
            relates_to: event.relates_to,
            redacted: event.redacted,
            edited: event.edited,
            sender_trust: event.sender_trust,
            sender_mismatch: event.sender_mismatch,
            source: LinkedEventSourceDto::Homeserver,
            poll: None,
        }
    }
}

impl EventDto {
    /// Map a store [`TimelineRow`] into the wire DTO. `account_id` is threaded in
    /// from the request path because the store row doesn't carry it.
    pub fn from_row(account_id: Uuid, row: TimelineRow) -> Self {
        EventDto {
            account_id,
            event_id: row.event_id,
            room_id: row.room_id,
            sender: row.sender,
            state_key: row.state_key,
            prev_content: row.prev_content,
            arrival_order: row.arrival_order,
            origin_ts: row.origin_ts,
            r#type: row.event_type,
            content: row.content,
            body: row.decrypted_body_text,
            relates_to: row.relates_to,
            redacted: row.redaction_event_id.is_some(),
            redaction_event_id: row.redaction_event_id,
            redaction_arrival_order: row.redaction_arrival_order,
            sender_trust: row.sender_trust,
            utd_reason: row.utd_reason.map(UtdReasonDto::from),
            room_key_withheld: row.room_key_withheld.map(|(device_count, user_count)| {
                RoomKeyWithheldDto {
                    device_count,
                    user_count,
                }
            }),
            edited: row.edited,
            edit_count: row.edit_count,
            latest_edit_ts: row.latest_edit_ts,
            // The store builds this as a `{key: {count, senders, me, my_event_ids}}`
            // JSON object; deserialize it into the typed map. A malformed/absent
            // tally degrades to `None` rather than failing the whole row.
            reactions: row.reactions.and_then(|v| serde_json::from_value(v).ok()),
            poll: row.poll.map(PollDto::from),
            // Not stored: it answers for the rules at arrival, on live frames only.
            notifies: None,
        }
    }
}

/// Counts from the sender's identity-based key sharing policy at send time.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct RoomKeyWithheldDto {
    /// Devices from which Axon withheld the room key.
    pub device_count: i64,
    /// Distinct Matrix users with at least one excluded device, including the
    /// sending user if any of their devices were excluded.
    pub user_count: i64,
}

/// Why an event could not be decrypted (ADR 0136 decision 2).
///
/// A client that sees `kind: "withheld"` with `withheld_code: "m.unverified"`
/// while the account's `verified` is `false` can explain that the sender's app
/// does not share keys with unverified devices, and offer the verify and
/// recovery-key flows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct UtdReasonDto {
    /// The failure class.
    pub kind: UtdReasonKindDto,
    /// For `withheld`, the code the sender's device gave: `m.unverified`,
    /// `m.blacklisted`, `m.unauthorised`, `m.unavailable`, `m.no_olm`,
    /// `m.history_not_shared`, or a custom code (printable ASCII, at most 64
    /// bytes; a code that is not is dropped). `null` for other kinds.
    pub withheld_code: Option<String>,
    /// For `sender_not_trusted`, what the SDK found about the sender. `null`
    /// for other kinds.
    pub verification_level: Option<VerificationLevelDto>,
}

/// The class of a decryption failure (ADR 0136 decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UtdReasonKindDto {
    /// The key is unknown and no withheld notice arrived; it may still arrive.
    MissingKey,
    /// The sender's device declined to share the key; see `withheld_code`.
    Withheld,
    /// The key is present but the sender does not meet the account's trust
    /// requirement. Only once "exclude insecure devices" is on (ADR 0136
    /// Phase 1).
    SenderNotTrusted,
    /// Any other failure, such as a malformed or corrupt message.
    Other,
}

/// The SDK's verification level of a sender whose message was refused
/// (ADR 0136 decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationLevelDto {
    /// The sender's identity is cross-signed but not verified by us.
    UnverifiedIdentity,
    /// The sender's identity was verified and has since changed.
    VerificationViolation,
    /// The sending device is not cross-signed by its owner.
    UnsignedDevice,
    /// The sending device is unknown.
    MissingDevice,
    /// The key came from a source that cannot vouch for the device.
    InsecureSource,
    /// The session's device belongs to a different user than the event's
    /// sender, as with a bridge encrypting on a bridged user's behalf.
    MismatchedSender,
}

impl VerificationLevelDto {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "unverified_identity" => Self::UnverifiedIdentity,
            "verification_violation" => Self::VerificationViolation,
            "unsigned_device" => Self::UnsignedDevice,
            "missing_device" => Self::MissingDevice,
            "insecure_source" => Self::InsecureSource,
            "mismatched_sender" => Self::MismatchedSender,
            _ => return None,
        })
    }
}

impl From<axon_core::UtdReason> for UtdReasonDto {
    fn from(reason: axon_core::UtdReason) -> Self {
        use axon_core::UtdReasonKind;
        UtdReasonDto {
            kind: match reason.kind {
                UtdReasonKind::MissingKey => UtdReasonKindDto::MissingKey,
                UtdReasonKind::Withheld => UtdReasonKindDto::Withheld,
                UtdReasonKind::SenderNotTrusted => UtdReasonKindDto::SenderNotTrusted,
                UtdReasonKind::Other => UtdReasonKindDto::Other,
            },
            withheld_code: reason.withheld_code,
            verification_level: reason
                .verification_level
                .as_deref()
                .and_then(VerificationLevelDto::parse),
        }
    }
}

/// The per-event verification bundle (M7c): the durable at-decrypt trust
/// snapshot plus live cross-signing evidence. The two are deliberately separate
/// (ADR 0031) — the snapshot is what Matrix's evidence said when the event
/// arrived; `current` is read live and can differ.
#[derive(Debug, Serialize, ToSchema)]
pub struct VerificationBundleDto {
    /// Matrix event the bundle is about.
    pub event_id: String,
    /// Matrix user id of the event's sender.
    pub sender: String,
    /// The at-decrypt snapshot, or `null` for unencrypted events and a UTD not
    /// yet re-decrypted.
    pub snapshot: Option<TrustSnapshotDto>,
    /// The current (live) trust evidence.
    pub current: CurrentTrustDto,
}

/// The at-decrypt snapshot half of a [`VerificationBundleDto`].
#[derive(Debug, Serialize, ToSchema)]
pub struct TrustSnapshotDto {
    /// The sender-trust verdict at decrypt time (the same values as the
    /// timeline event's `sender_trust`).
    pub sender_trust: Option<String>,
    /// The coarse `verified`/`unverified` verification state at decrypt time.
    pub verification_state: Option<String>,
    /// The sending device's id at decrypt time.
    pub device_id: Option<String>,
    /// The sending device's curve25519 identity key.
    pub curve25519_key: Option<String>,
    /// The sending device's claimed ed25519 signing key.
    pub ed25519_key: Option<String>,
    /// The Megolm session id the event was encrypted with.
    pub session_id: Option<String>,
    /// Whether the Megolm key reached axon forwarded (key-share) rather than
    /// directly from the sender's device.
    pub forwarded: Option<bool>,
    /// If forwarded, the user id that forwarded the key.
    pub forwarder_user_id: Option<String>,
    /// If forwarded, the device id that forwarded the key.
    pub forwarder_device_id: Option<String>,
}

/// The live evidence half of a [`VerificationBundleDto`].
#[derive(Debug, Serialize, ToSchema)]
pub struct CurrentTrustDto {
    /// Whether the sending device is currently known to axon. Always `false`
    /// when the snapshot's verdict is `mismatched_sender`: the session's device
    /// belongs to another user, so axon does not look one up.
    pub device_known: bool,
    /// Whether the sending device is currently cross-signed by the sender's own
    /// master key. `null` when the device isn't known.
    pub device_cross_signed: Option<bool>,
    /// Whether the sender's user identity is currently known.
    pub identity_known: bool,
    /// Whether the sender's identity is currently verified. `null` when unknown.
    pub identity_verified: Option<bool>,
    /// Whether the sender's identity is currently in a verification violation
    /// (previously verified, identity since changed). `null` when unknown.
    pub verification_violation: Option<bool>,
    /// Whether the sender's identity was ever previously verified. `null` when
    /// unknown.
    pub previously_verified: Option<bool>,
    /// The sender's current master cross-signing key (base64), if known.
    pub master_key: Option<String>,
}

impl VerificationBundleDto {
    /// Map a port-layer [`TrustBundle`](crate::trust::TrustBundle) into the wire
    /// DTO, threading in the `event_id` from the request path.
    pub fn from_bundle(event_id: String, bundle: crate::trust::TrustBundle) -> Self {
        VerificationBundleDto {
            event_id,
            sender: bundle.sender,
            snapshot: bundle.snapshot.map(|s| TrustSnapshotDto {
                sender_trust: s.sender_trust,
                verification_state: s.verification_state,
                device_id: s.device_id,
                curve25519_key: s.curve25519_key,
                ed25519_key: s.ed25519_key,
                session_id: s.session_id,
                forwarded: s.forwarded,
                forwarder_user_id: s.forwarder_user_id,
                forwarder_device_id: s.forwarder_device_id,
            }),
            current: CurrentTrustDto {
                device_known: bundle.current.device_known,
                device_cross_signed: bundle.current.device_cross_signed,
                identity_known: bundle.current.identity_known,
                identity_verified: bundle.current.identity_verified,
                verification_violation: bundle.current.verification_violation,
                previously_verified: bundle.current.previously_verified,
                master_key: bundle.current.master_key,
            },
        }
    }
}

/// One Matrix device of a user, as reported by `GET …/devices` — the picker a
/// client shows before starting SAS verification (M16, ADR 0060).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceDto {
    pub device_id: String,
    pub display_name: Option<String>,
    /// Locally *or* cross-signing trusted — the SDK's combined predicate. A
    /// UI can use this alone as "trusted / not trusted".
    pub is_verified: bool,
    /// Cross-signed specifically by the device owner's own master key — the
    /// finer-grained signal the verification bundle (ADR 0031) also exposes
    /// for a sender's device.
    pub is_cross_signed_by_owner: bool,
    /// Raw local trust state (`"verified"` | `"black_listed"` | `"ignored"` |
    /// `"unset"`).
    pub local_trust_state: String,
    /// Encryption algorithms this device advertises, e.g.
    /// `"m.megolm.v1.aes-sha2"`.
    pub algorithms: Vec<String>,
}

/// Response body for `GET …/devices`: the resolved target user plus their
/// devices, read live from the SDK — never persisted (M16, ADR 0060).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceListDto {
    /// The Matrix user id the devices belong to — either the account's own
    /// `user_id` (self, when `?user_id=` was omitted) or the requested one.
    pub user_id: String,
    pub devices: Vec<DeviceDto>,
}

impl From<crate::devices::DeviceList> for DeviceListDto {
    fn from(list: crate::devices::DeviceList) -> Self {
        DeviceListDto {
            user_id: list.user_id,
            devices: list
                .devices
                .into_iter()
                .map(|d| DeviceDto {
                    device_id: d.device_id,
                    display_name: d.display_name,
                    is_verified: d.is_verified,
                    is_cross_signed_by_owner: d.is_cross_signed_by_owner,
                    local_trust_state: d.local_trust_state,
                    algorithms: d.algorithms,
                })
                .collect(),
        }
    }
}

/// One member of a room as returned by `GET …/rooms/{room_id}/members`. Derived
/// from the current resolved `m.room.member` state row for the user.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberDto {
    /// Matrix user ID (the `m.room.member` state key).
    pub user_id: String,
    /// Membership value from the event content: `join`, `invite`, `leave`, `ban`.
    pub membership: String,
    /// Display name from the event content, if set.
    pub display_name: Option<String>,
    /// Resolved avatar `mxc://` URI for this member, if known. Prefers the
    /// current room membership event's `avatar_url`; may fall back to cached
    /// room-member profile data from the sync engine.
    pub avatar_url: Option<String>,
}

impl MemberDto {
    pub fn from_state_row(row: axon_store::RoomStateRow) -> Self {
        let membership = row
            .content
            .as_ref()
            .and_then(|c| c.get("membership"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let display_name = row
            .content
            .as_ref()
            .and_then(|c| c.get("displayname"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let avatar_url = row
            .content
            .as_ref()
            .and_then(|c| c.get("avatar_url"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        MemberDto {
            user_id: row.state_key,
            membership,
            display_name,
            avatar_url,
        }
    }
}

/// One space-child entry (`GET …/rooms/{room_id}/space/children`, issue #404,
/// ADR 0084): an `m.space.child` tuple enriched with the child room's own
/// cached display fields — `name`/`avatar_url`/`room_type` are `None` when
/// Axon doesn't know that room (e.g. the account was never joined to it).
#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceChildDto {
    /// The child room's id (the `m.space.child` state key).
    pub room_id: String,
    /// Federation-resolution hints (`content.via`) for a child Axon has no
    /// direct path to.
    pub via: Vec<String>,
    /// MSC1772 sort key, if set. Children are returned already ordered by
    /// this field (ascending, absent sorts last), then `origin_ts`, then
    /// `room_id`.
    pub order: Option<String>,
    /// Whether the child is flagged as suggested (`content.suggested`,
    /// `false` when absent).
    pub suggested: bool,
    /// The child room's cached `m.room.name`, if known.
    pub name: Option<String>,
    /// The child room's cached avatar `mxc://` URI (`m.room.avatar`), if known.
    pub avatar_url: Option<String>,
    /// The child room's `m.room.create` `type` (e.g. `m.space`), if known.
    pub room_type: Option<String>,
}

impl From<SpaceChildRow> for SpaceChildDto {
    fn from(r: SpaceChildRow) -> Self {
        SpaceChildDto {
            room_id: r.room_id,
            via: r.via,
            order: r.order,
            suggested: r.suggested,
            name: r.name,
            avatar_url: r.avatar_url,
            room_type: r.room_type,
        }
    }
}

/// One child in a page of `GET …/rooms/{room_id}/space/hierarchy` (ADR 0128
/// decision 1): every [`SpaceChildDto`] field, from local synced state, plus
/// where the row came from and whether the account is joined to the child.
///
/// `order` is the normalized MSC1772 order the row was sorted by: an `order`
/// that is not a string of at most 50 printable ASCII characters is `null`
/// here, because the spec treats it as absent.
#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceHierarchyChildDto {
    #[serde(flatten)]
    pub child: SpaceChildDto,
    /// The space whose `m.space.child` link produced this row. Always the
    /// requested space for now; nested reads may add rows from subspaces.
    pub parent_room_id: String,
    /// Whether the account's own membership in the child is `join`.
    pub joined: bool,
    /// What the account's homeserver last said about the child, from a crawl
    /// of a linking space or a room-summary read of the child (ADR 0128
    /// decisions 4 and 5), or `null` when Axon has no such answer. Always `null` for a joined child, whose
    /// synced fields are authoritative. A child that a later complete crawl
    /// no longer returned keeps a non-null value with status `not_returned`
    /// and no summary fields.
    pub discovered: Option<crate::space_discovery::DiscoveredRoomDto>,
}

impl SpaceHierarchyChildDto {
    pub fn from_row(parent_room_id: &str, row: SpaceHierarchyRow) -> Self {
        SpaceHierarchyChildDto {
            child: SpaceChildDto::from(row.child),
            parent_room_id: parent_room_id.to_owned(),
            joined: row.joined,
            discovered: row
                .discovered
                .filter(|_| !row.joined)
                .and_then(crate::space_discovery::DiscoveredRoomDto::from_row),
        }
    }
}

/// A page of `GET …/rooms/{room_id}/space/hierarchy` (ADR 0128 decision 1).
#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceHierarchyPage {
    /// The space that was read.
    pub room_id: String,
    /// Up to `limit` children in MSC1772 order, strictly after the request's
    /// `cursor`.
    pub children: Vec<SpaceHierarchyChildDto>,
    /// Pass as `cursor` to read the next page; `null` only on the last page.
    /// Nothing is dropped silently: a space of any size pages to the end.
    pub next_cursor: Option<String>,
    /// The space's current child links (an `m.space.child` with a valid
    /// `via`), counted in the same snapshot as the page, so a client can show
    /// "120 of 1,340".
    pub total_children: i64,
    /// The space's discovery crawl, returned whether or not the read asked
    /// for `enrich`, so it is the source of truth after a reconnect.
    pub discovery: crate::space_discovery::SpaceDiscoveryDto,
}

/// One space-parent entry (`GET …/rooms/{room_id}/space/parents`, issue #404,
/// ADR 0084) — the reverse lookup of [`SpaceChildDto`]: the spaces `room_id`
/// claims to belong to, each enriched the same way.
#[derive(Debug, Serialize, ToSchema)]
pub struct SpaceParentDto {
    /// The parent space's room id (the `m.space.parent` state key).
    pub room_id: String,
    /// Federation-resolution hints (`content.via`).
    pub via: Vec<String>,
    /// Whether this parent is the canonical one (`content.canonical`, `false`
    /// when absent).
    pub canonical: bool,
    /// The parent's cached `m.room.name`, if known.
    pub name: Option<String>,
    /// The parent's cached avatar `mxc://` URI, if known.
    pub avatar_url: Option<String>,
    /// The parent's `m.room.create` `type` (normally `m.space`), if known.
    pub room_type: Option<String>,
}

impl From<SpaceParentRow> for SpaceParentDto {
    fn from(r: SpaceParentRow) -> Self {
        SpaceParentDto {
            room_id: r.room_id,
            via: r.via,
            canonical: r.canonical,
            name: r.name,
            avatar_url: r.avatar_url,
            room_type: r.room_type,
        }
    }
}

/// Room info (`GET …/rooms/{room_id}/info`, issue #404, ADR 0084): four small
/// "what kind of room is this" singleton state reads and cached SDK counts.
/// Each state field is `None` when the room has no such state set (or is unknown
/// to Axon) — an unknown room reads as all-`None`, not a 404.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomInfoDto {
    /// SDK summary counts; null before observation or after loss of membership.
    /// A `room_details.changed` frame naming `member_counts` follows each
    /// change the reconciler stores or clears.
    pub member_counts: Option<RoomMemberCountsDto>,
    /// Room-member identity warnings. An empty list means none are known.
    /// Null means the room is unobserved or ineligible for identity tracking.
    /// Re-read after `room_details.changed` names `identity_changes`, and on reconnect.
    pub identity_changes: Option<Vec<crate::RoomIdentityChangeDto>>,
    /// `m.room.join_rules` `content.join_rule`
    /// (`invite`/`public`/`knock`/`restricted`/`knock_restricted`/…).
    pub join_rule: Option<String>,
    /// `m.room.history_visibility` `content.history_visibility`.
    pub history_visibility: Option<String>,
    /// `m.room.guest_access` `content.guest_access`.
    pub guest_access: Option<String>,
    /// `m.room.encryption` `content.algorithm`, or `None` if the room is
    /// unencrypted. Matrix has no mechanism to turn encryption back off, so
    /// once this is `Some` it stays `Some`.
    pub encryption_algorithm: Option<String>,
}

/// Cached SDK summary, independent of the partial member list.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomMemberCountsDto {
    pub joined: i64,
    pub invited: i64,
    /// Database-clock time in Unix milliseconds when this count pair changed locally.
    /// Unchanged confirmations retain this timestamp; it is not a freshness signal.
    pub observed_at: i64,
}

/// Upgrade chain (`GET …/rooms/{room_id}/upgrade`, issue #404, ADR 0084):
/// where a tombstoned room's replacement lives, and/or where this room was
/// upgraded from. Deliberately not folded into `RoomDto` — `list_rooms`
/// already excludes tombstoned rooms from `/v1/rooms`, so a `RoomDto` field
/// there would be unreachable for the one room it matters for; this is a
/// direct by-id read instead, for a client that already holds the old room's
/// id (e.g. from local history).
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomUpgradeDto {
    /// The successor room id, from `m.room.tombstone` `content.replacement_room`.
    /// `None` unless this room has been tombstoned.
    pub tombstoned_to: Option<String>,
    /// The predecessor room id, from `m.room.create` `content.predecessor.room_id`.
    /// `None` unless this room was created as an upgrade of another.
    pub upgraded_from: Option<String>,
}

/// Request body for sending a message (`POST …/rooms/{room_id}/send`). Sent as an
/// `m.room.message`; `account_id`/`room_id` come from the path.
///
/// `body` is the plain-text content (and the fallback for clients that don't
/// render formatting). To send rich text, supply `format` *and* `formatted_body`
/// together: `format` must be `org.matrix.custom.html` and `formatted_body` the
/// rendered HTML. Axon carries them verbatim — it never interprets `body` as
/// Markdown.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SendMessageRequest {
    /// Optional client transaction UUID. Keep it across retries of the same send.
    #[serde(default)]
    pub txn_id: Option<Uuid>,
    /// Bundled URL previews (ADR 0125). Omitted/null preserves legacy sending;
    /// [] explicitly disables previews. At most 8; individual string ceilings
    /// use UTF-16 code units (URL 4096, title 300, description 1000, site 120).
    /// The entire resolved preview array must fit 32768 canonical JSON UTF-8
    /// bytes. Preview-aware messages also use a conservative 40960-byte
    /// content budget (including formatting/relations and reserved SDK media
    /// descriptors), leaving room for encryption and federation overhead.
    /// Overflow is a definite 413, before claiming any uploads or dispatch.
    #[serde(default, deserialize_with = "deserialize_previews")]
    #[schema(max_items = 8)]
    pub url_previews: Option<Vec<LinkPreviewRequest>>,
    /// The plain-text message body (and formatting fallback).
    pub body: String,
    /// Markup name for `formatted_body` — only `org.matrix.custom.html`. Must be
    /// paired with `formatted_body`.
    #[serde(default)]
    pub format: Option<String>,
    /// The rendered HTML body. Must be paired with `format`.
    #[serde(default)]
    pub formatted_body: Option<String>,
    /// Send as a reply to this event id (`m.in_reply_to`). Optional.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Send into this thread, identified by its root event id
    /// (`rel_type: m.thread`). Optional; when set with `reply_to`, the reply is
    /// scoped to the thread. Without `reply_to`, this is a thread member, not a
    /// reply.
    #[serde(default)]
    pub thread_root: Option<String>,
}

/// Bounded raster ImageInfo metadata for a sticker. All fields are optional;
/// an empty object is valid when the source pack has no metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct StickerInfoDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mimetype: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_animated: Option<bool>,
}

/// Send an existing MXC image as an `m.sticker`, without uploading it again.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SendStickerRequest {
    /// Optional client transaction UUID. Keep it across retries of the same send.
    #[serde(default)]
    pub txn_id: Option<Uuid>,
    /// A nonblank plain-text description, at most 1,024 UTF-8 bytes.
    pub body: String,
    pub url: String,
    #[serde(default)]
    pub info: Option<StickerInfoDto>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub thread_root: Option<String>,
}

/// Request body for starting a poll (`POST …/rooms/{room_id}/polls`; ADR 0155).
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreatePollRequest {
    /// Optional client transaction UUID. Keep it across retries of the same send.
    #[serde(default)]
    pub txn_id: Option<Uuid>,
    /// The question, as plain text. Not blank.
    pub question: String,
    /// The answers, in order, as plain text. None may be blank. The server gives
    /// each one its ID, which votes name.
    #[schema(min_items = 2, max_items = 20)]
    pub answers: Vec<String>,
    /// When the poll shows its results. A poll cannot be made disclosed later.
    pub kind: PollKindDto,
    /// How many answers one person may pick, from 1 to the number of answers.
    #[schema(minimum = 1, maximum = 20)]
    pub max_selections: u64,
    /// Send as a reply to this event id (`m.in_reply_to`). Optional.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Send into this thread, identified by its root event id. Optional.
    #[serde(default)]
    pub thread_root: Option<String>,
}

/// Request body for voting in a poll (`POST …/polls/{event_id}/votes`).
#[derive(Debug, Deserialize, ToSchema)]
pub struct VoteInPollRequest {
    /// Optional client transaction UUID. Keep it across retries of the same send.
    #[serde(default)]
    pub txn_id: Option<Uuid>,
    /// The IDs of the answers picked, at most the poll's `max_selections`. They
    /// replace the account's earlier vote. An empty list withdraws it. Repeats
    /// count once.
    pub answer_ids: Vec<String>,
}

/// Optional request body for ending a poll (`POST …/polls/{event_id}/end`).
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct EndPollRequest {
    /// Optional client transaction UUID. Keep it across retries of the same send.
    #[serde(default)]
    pub txn_id: Option<Uuid>,
}

/// A text or sticker message submitted through the receipt route.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "kind", content = "message", rename_all = "snake_case")]
pub enum ReceiptedMessageRequest {
    Text(SendMessageRequest),
    Sticker(SendStickerRequest),
}

/// Request body for sending a staged media upload into a room
/// (`POST …/rooms/{room_id}/send-media`). The `upload_id` must refer to an
/// unsent staged upload owned by the path account.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SendMediaRequest {
    /// Bundled previews for the caption. Same limits/413 behavior as
    /// SendMessageRequest.url_previews. Nonempty previews require a caption.
    /// A thumbnail is uploaded as protected preview media, not a chat message.
    #[serde(default, deserialize_with = "deserialize_previews")]
    #[schema(max_items = 8)]
    pub url_previews: Option<Vec<LinkPreviewRequest>>,
    /// Server-issued staged upload id returned by `POST …/media/uploads`.
    pub upload_id: Uuid,
    /// Optional media caption. When absent — or empty — Axon uses the staged
    /// filename as the Matrix event body.
    #[serde(default)]
    pub caption: Option<String>,
    /// Markup name for `formatted_body` — only `org.matrix.custom.html`. Must be
    /// paired with `formatted_body`, and requires `caption`: Matrix defines
    /// formatting only for a media caption (MSC2530).
    #[serde(default)]
    pub format: Option<String>,
    /// The caption rendered as HTML. Must be paired with `format`; `caption` is
    /// its plain-text fallback.
    #[serde(default)]
    pub formatted_body: Option<String>,
    /// Send as a reply to this event id (`m.in_reply_to`). Optional.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Send into this thread, identified by its root event id
    /// (`rel_type: m.thread`). Optional; when set with `reply_to`, the reply
    /// is scoped to the thread. Without `reply_to`, this is a thread member,
    /// not a reply.
    #[serde(default)]
    pub thread_root: Option<String>,
    /// What the event's `info` declares besides the size and type (ADR 0142
    /// section 4). Send it only to a server whose `GET /v1/capabilities` has
    /// `send_media_thumbnails`; an older one ignores it.
    #[serde(default)]
    pub info: Option<SendMediaInfo>,
    /// A second staged upload, staged with kind `image`, to send as this
    /// media's thumbnail or poster: PNG, JPEG or WebP, at most 2 MiB and
    /// 4,000,000 pixels, with a type matching its bytes. Accepted for
    /// `image`, `video` and `file`, and refused for `audio`. The server
    /// re-encodes it to fit inside 800 × 600, upright, as JPEG or (for real
    /// transparency) PNG. It is consumed when the event is sent and released
    /// when the send fails, whether or not it made it into the event: a
    /// thumbnail is best-effort, and never fails a send that would succeed
    /// without it. An invalid one is a `400`. Send it only when
    /// `send_media_thumbnails` is advertised: an older server ignores it and
    /// leaves it staged until it expires.
    #[serde(default)]
    pub thumbnail_upload_id: Option<Uuid>,
    /// The client's id for this send, kept across its retries (ADR 0142
    /// section 4). A retry with the same id in the same room joins the send
    /// still in flight, or, within 10 minutes of its success, gets its event
    /// id without sending again; the retry's own staged uploads are then
    /// deleted. A retry whose caption, relation, `info`, thumbnail or
    /// previews differ from the first send's is a `409`, and keeps its
    /// uploads. The check cannot see which file is sent, so the id must be
    /// unique to one file: another file sent with the same id and the same
    /// caption within 10 minutes is taken for a retry, answered with the
    /// first event, and never sent.
    ///
    /// A send that failed, a `504` included, is not remembered: Axon cannot
    /// learn the outcome of a call it stopped waiting for. Its retry uploads
    /// and sends again, under the same Matrix transaction id, so a homeserver
    /// that completed the first send returns that event instead of posting
    /// another. Deduplication holds only against a server that advertises
    /// `send_media_thumbnails`.
    #[serde(default)]
    #[schema(min_length = 1, max_length = 64, pattern = "^[A-Za-z0-9._~-]+$")]
    pub txn_id: Option<String>,
}

/// Request body for an asynchronous media send
/// (`POST …/rooms/{room_id}/send-media/async`, ADR 0143 section 1): the
/// `send-media` body, with `txn_id` required, and `retry_of` for a retry.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SendMediaAsyncRequest {
    #[serde(flatten)]
    pub send: SendMediaRequest,
    /// The failed attempt this request retries, from the send's status.
    /// Omit it for the initial request, and to look a send up after losing
    /// its `202`. A retry needs the send to be `failed` with `retry_allowed`,
    /// and this to be its current `attempt`; with fresh staged uploads of the
    /// same files, and otherwise the same body.
    #[serde(default)]
    #[schema(minimum = 1)]
    pub retry_of: Option<i32>,
}

/// Where an asynchronous media send is (ADR 0143 section 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaSendStateDto {
    /// Accepted, waiting for a worker.
    Queued,
    /// Uploading the media to the homeserver.
    Uploading,
    /// Every medium is uploaded; the event is being sent.
    Sending,
    /// The event was sent: `event_id` names it.
    Sent,
    /// The attempt failed, and nothing was sent: `error` says why, and
    /// whether the client may retry.
    Failed,
    /// The event request may have reached the homeserver, and Axon cannot
    /// tell whether it stored the event. The send is never sent again.
    OutcomeUnknown,
}

impl From<axon_core::media_attempt::MediaSendPhase> for MediaSendStateDto {
    fn from(phase: axon_core::media_attempt::MediaSendPhase) -> Self {
        use axon_core::media_attempt::MediaSendPhase as P;
        match phase {
            P::Queued => Self::Queued,
            P::Uploading => Self::Uploading,
            P::Sending => Self::Sending,
            P::Sent => Self::Sent,
            P::Failed => Self::Failed,
            P::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

/// Why an asynchronous media send failed.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MediaSendErrorDto {
    /// A stable code: `invalid`, `account_unavailable`, `identity_changed`,
    /// `not_connected`, `room_not_found`, `forbidden`, `upload_too_large`,
    /// `timeout`, `upstream_error`, `encryption_check_failed`,
    /// `encryption_downgrade`, `encryption_changed`, `trust_refused`,
    /// `event_too_large`, `event_rejected`, `rate_limited`, `unauthorized`,
    /// `internal` or `queue_timeout`. A client treats an unknown code as a
    /// failure with no more detail.
    pub code: String,
    /// Whether the client may retry this send with `retry_of` set to the
    /// status's `attempt`. Its staged uploads stay for 15 minutes at most;
    /// after that it stages the same files again.
    pub retry_allowed: bool,
}

/// The status of an asynchronous media send (ADR 0143 section 1), as `GET
/// …/send-media/async/{send_id}` returns it and `media_send.updated` carries
/// it on `/v1/ws`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MediaSendStatusDto {
    /// Axon's id for the send, from the `Location` of its `202`.
    pub send_id: Uuid,
    /// The client's `txn_id`.
    pub txn_id: String,
    pub room_id: String,
    /// The latest accepted attempt, from 1.
    pub attempt: i32,
    /// Increases with every change. A client ignores a status whose revision
    /// is lower than one it has seen, whichever of the response, the socket
    /// or a `GET` brought it.
    pub revision: i64,
    pub state: MediaSendStateDto,
    /// The sent event. Present when `state` is `sent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// Present when `state` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<MediaSendErrorDto>,
    /// Present when `state` is `outcome_unknown`: whether the session that
    /// sent it can still prove the event was stored, which would move the
    /// send to `sent`. Once `false`, the outcome stays unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation_open: Option<bool>,
}

impl From<axon_core::media_attempt::MediaSendStatus> for MediaSendStatusDto {
    fn from(status: axon_core::media_attempt::MediaSendStatus) -> Self {
        use axon_core::media_attempt::MediaSendPhase as P;
        Self {
            send_id: status.send_id,
            txn_id: status.txn_id,
            room_id: status.room_id,
            attempt: status.attempt,
            revision: status.revision,
            state: status.state.into(),
            event_id: status.event_id.filter(|_| status.state == P::Sent),
            error: (status.state == P::Failed).then(|| MediaSendErrorDto {
                code: status.error_code.unwrap_or_default(),
                retry_allowed: status.retry_allowed,
            }),
            reconciliation_open: (status.state == P::OutcomeUnknown)
                .then_some(status.reconciliation_open),
        }
    }
}

/// `info` of a [`SendMediaRequest`] (ADR 0142 section 4). Each field is
/// optional, and each value must be at least 1 and at most 2^53 − 1.
/// `width` and `height` come together, and are accepted for `image` and
/// `video`; `duration_ms` is accepted for `video` and `audio`. Anything else
/// is a `400`. The values are sent in the event's `info` as given.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SendMediaInfo {
    #[serde(default)]
    #[schema(minimum = 1, maximum = 9007199254740991_u64)]
    pub width: Option<u64>,
    #[serde(default)]
    #[schema(minimum = 1, maximum = 9007199254740991_u64)]
    pub height: Option<u64>,
    #[serde(default)]
    #[schema(minimum = 1, maximum = 9007199254740991_u64)]
    pub duration_ms: Option<u64>,
}

/// Request body for editing a message (`PUT …/events/{event_id}`). Replaces the
/// target event's text via an `m.replace` relation.
///
/// Like [`SendMessageRequest`], `format` + `formatted_body` are optional and must
/// be supplied together to set rich text on the replacement.
///
/// The replacement keeps the target's `msgtype`. For a text, notice, or emote,
/// `body` is the new text. For an image, file, audio, or video message, `body`
/// is the new *caption*: the media and its filename are kept, and an empty
/// `body` (or one equal to the filename) removes the caption. Editing any other
/// kind of message is a `400`.
///
/// Link previews (ADR 0132 section 8) go in the replacement's `m.new_content`,
/// with an explicit `[]` in its top-level fallback. Whether a server supports
/// `url_previews` here is `GET /v1/capabilities`' `edit_url_previews`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EditRequest {
    /// Omitted or null: carry the message's current previews forward, keeping,
    /// in order, those whose link is still a complete bare link in `body`.
    /// A message with no preview field gets none; one with a field whose links
    /// are all gone, or whose new formatted body has a spoiler, gets `[]`.
    /// Carried previews degrade to fit the size budget: whole entries, last
    /// first, then `[]`, then no field.
    ///
    /// `[]`: no previews. A list: the whole set, at most 8, each a new preview
    /// (with the send limits, and an optional `image_upload_id`) or a `keep`
    /// entry. Every entry's link must be a complete bare link in `body`. As on
    /// a send, a list is the client's choice: the spoiler rule above applies
    /// only to carry-forward. The replacement must fit 40960 bytes and its
    /// previews 32768, as on a send; overflow is a definite 413 before any
    /// upload or dispatch.
    #[serde(default, deserialize_with = "deserialize_previews")]
    #[schema(max_items = 8)]
    pub url_previews: Option<Vec<EditPreviewRequest>>,
    /// The new plain-text message body, or a media message's new caption (and
    /// formatting fallback).
    pub body: String,
    /// Markup name for `formatted_body` — only `org.matrix.custom.html`. Must be
    /// paired with `formatted_body`.
    #[serde(default)]
    pub format: Option<String>,
    /// The rendered HTML body. Must be paired with `format`.
    #[serde(default)]
    pub formatted_body: Option<String>,
}

/// Optional features this server supports (`GET /v1/capabilities`). An older
/// server has no such route, and its `404` means none of them.
#[derive(Debug, Serialize, ToSchema)]
pub struct CapabilitiesDto {
    /// An edit accepts `url_previews` and carries a message's previews forward
    /// when it omits them (ADR 0132 section 8).
    pub edit_url_previews: bool,
    /// The kinds `POST …/media/uploads` accepts (ADR 0142 section 1). A server
    /// without this field accepts only `image` and `file`, and rejects any
    /// other kind when staging, so a client stages a video or audio file as
    /// `video` or `audio` only when it is listed here, and as `file` otherwise.
    /// This server always sends it; the schema marks it optional because a
    /// server that predates it answers without it.
    #[schema(required = false)]
    pub media_upload_kinds: Vec<MediaUploadKindDto>,
    /// `send-media` accepts and applies `info`, `thumbnail_upload_id` and
    /// `txn_id` (ADR 0142 section 1). A server without this field ignores all
    /// three, so a client sends a thumbnail only when this is true, and relies
    /// on `txn_id` deduplication only then. The schema marks it optional
    /// because a server that predates it answers without it.
    #[schema(required = false)]
    pub send_media_thumbnails: bool,
    /// `POST …/send-media/async` and its status route are available (ADR
    /// 0143 section 1). A server without this field has neither, so a client
    /// sends media with `POST …/send-media` then. The schema marks it
    /// optional because a server that predates it answers without it.
    #[schema(required = false)]
    pub send_media_async: bool,
    /// Durable transaction receipts for text and sticker sends.
    #[schema(required = false)]
    pub message_send_receipts: bool,
    /// `POST …/rooms/{room_id}/polls` and its `votes` and `end` routes are
    /// available, with durable transaction receipts (ADR 0155 section 7). A
    /// client offers to create, vote in or end a poll only when this is true.
    #[schema(required = false)]
    pub polls: bool,
    /// `GET`, `POST` and `PUT …/image-packs…` and `…/rooms/{room_id}/image-packs`
    /// are available (ADR 0156 section 5). A client offers to create, edit or
    /// enable a pack only when this is true.
    #[schema(required = false)]
    pub image_pack_management: bool,
}

/// Request body for reacting to an event (`POST …/events/{event_id}/reactions`).
#[derive(Debug, Deserialize, ToSchema)]
pub struct ReactRequest {
    /// The reaction key — typically an emoji.
    pub key: String,
    /// Optional custom-image name. Requires a structurally valid MXC key.
    /// At most 100 UTF-8 bytes before trimming, nonblank, with no C0/C1 controls.
    /// Sent as `shortcode` in the original reaction event, never as its key.
    #[serde(default)]
    pub shortcode: Option<String>,
}

/// Query parameters for redaction (`DELETE …/events/{event_id}`).
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct RedactQuery {
    /// Optional human-readable reason recorded on the redaction.
    pub reason: Option<String>,
}

/// Result of a successful mutation: the id of the event the homeserver created
/// (the message, the replacement, the redaction, or the reaction).
#[derive(Debug, Serialize, ToSchema)]
pub struct SendResultDto {
    /// The created Matrix event id.
    pub event_id: String,
    /// Room key exclusions recorded for this outgoing event, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_key_withheld: Option<RoomKeyWithheldDto>,
}

impl SendResultDto {
    pub(crate) fn new(event_id: String) -> Self {
        Self {
            event_id,
            room_key_withheld: None,
        }
    }
}

/// Request body for marking a room read (`POST …/rooms/{room_id}/read`; ADR
/// 0067). Sets both the public read receipt and the private fully-read marker in
/// one homeserver call.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ReadReceiptRequest {
    /// The event to acknowledge, sent to the homeserver verbatim.
    ///
    /// A receipt is interpreted in arrival order, while every axon read surface
    /// sorts by `origin_ts` — so this must be the event with the greatest
    /// [`EventDto::arrival_order`] **among those the client has displayed**, which
    /// is not generally the last event in display order (ADR 0089). Only the
    /// client knows what it displayed, so only the client can choose this; axon
    /// does not second-guess it.
    pub event_id: String,
}

/// Body of `POST /v1/rooms/read`: the rooms to mark read (ADR 0153).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkRoomsReadRequest {
    /// The rooms, at most 100. Repeats are answered once.
    #[schema(max_items = 100)]
    pub rooms: Vec<RoomRefDto>,
}

/// What marking one room read came to (`POST /v1/rooms/read`; ADR 0153).
/// Exactly one of `event_id` and `error` is present.
#[derive(Debug, Serialize, ToSchema)]
pub struct MarkRoomReadResultDto {
    /// Axon account the room belongs to.
    pub account_id: Uuid,
    /// Matrix room ID.
    pub room_id: String,
    /// The event the receipt named, once the homeserver accepted it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    /// Why the room was not marked read, with the codes `POST …/read` answers.
    /// Also `no_events` when the server holds no event of the room to name, and
    /// `internal` when it could not read its own copy. After `gateway_timeout`
    /// the receipt may still have landed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<crate::response::ErrorBody>,
}

/// Request body for setting this account's typing indicator
/// (`PUT …/rooms/{room_id}/typing`; ADR 0068 M19a).
#[derive(Debug, Deserialize, ToSchema)]
pub struct TypingRequest {
    /// Whether the account is now typing in this room. Setting `false` clears
    /// an active typing indicator early instead of waiting for it to expire.
    pub typing: bool,
}

/// Request body for inviting a user to a room
/// (`POST …/rooms/{room_id}/invite`; ADR 0068 M19b).
#[derive(Debug, Deserialize, ToSchema)]
pub struct InviteRequest {
    /// The invited user's Matrix id (`@user:server`).
    pub user_id: String,
}

/// Request body shared by the user-targeted membership actions that carry an
/// optional reason — `kick`, `ban`, `unban` (ADR 0068 M19b). Matrix models all
/// three with the same `{user_id, reason?}` shape.
#[derive(Debug, Deserialize, ToSchema)]
pub struct MemberActionRequest {
    /// The target user's Matrix id (`@user:server`).
    pub user_id: String,
    /// Optional human-readable reason recorded on the membership change.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Request body for joining a room by id or alias (`POST …/rooms/join`;
/// ADR 0068 M19c).
#[derive(Debug, Deserialize, ToSchema)]
pub struct JoinRoomRequest {
    /// The room id (`!room:server`) or alias (`#room:server`) to join.
    pub room_id_or_alias: String,
    /// Federation-resolution hints (ruma's `via`) for an alias/id this
    /// account's client has no direct path to.
    #[serde(default)]
    pub server_names: Vec<String>,
}

/// Request body for knocking on a room (`POST …/rooms/knock`; ADR 0068 M19c).
#[derive(Debug, Deserialize, ToSchema)]
pub struct KnockRoomRequest {
    /// The room id (`!room:server`) or alias (`#room:server`) to knock on.
    pub room_id_or_alias: String,
    /// Optional human-readable reason shown to the room's members.
    #[serde(default)]
    pub reason: Option<String>,
    /// Federation-resolution hints (ruma's `via`) for an alias/id this
    /// account's client has no direct path to.
    #[serde(default)]
    pub server_names: Vec<String>,
}

/// Request body for creating a DM (`POST …/rooms/dm`; ADR 0068 M19c).
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateDmRequest {
    /// The other participant's Matrix id (`@user:server`).
    pub user_id: String,
}

/// A room-creation preset (see `axon_core::RoomPreset`), mirroring the three
/// Matrix defines. Variant names deliberately drop the shared `Chat` suffix
/// the Matrix spec's own vocabulary uses; the wire values (`private_chat`,
/// `public_chat`, `trusted_private_chat`) are preserved via explicit renames.
#[derive(Debug, Deserialize, ToSchema)]
pub enum RoomPresetDto {
    #[serde(rename = "private_chat")]
    Private,
    #[serde(rename = "public_chat")]
    Public,
    #[serde(rename = "trusted_private_chat")]
    TrustedPrivate,
}

impl From<RoomPresetDto> for RoomPreset {
    fn from(preset: RoomPresetDto) -> Self {
        match preset {
            RoomPresetDto::Private => RoomPreset::Private,
            RoomPresetDto::Public => RoomPreset::Public,
            RoomPresetDto::TrustedPrivate => RoomPreset::TrustedPrivate,
        }
    }
}

/// Request body for creating a room (`POST …/rooms`; ADR 0068 M19c) — the
/// minimal-but-useful subset of the Matrix `createRoom` endpoint exposed to
/// API clients. An empty body is valid: it creates a private, unencrypted,
/// unnamed room.
#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateRoomRequestDto {
    /// Room name (`m.room.name`), if set.
    #[serde(default)]
    pub name: Option<String>,
    /// Room topic (`m.room.topic`), if set.
    #[serde(default)]
    pub topic: Option<String>,
    /// Users to invite on creation (`@user:server`).
    #[serde(default)]
    pub invite: Vec<String>,
    /// Whether to set the `is_direct` flag on the invites this creates.
    #[serde(default)]
    pub is_direct: bool,
    /// Whether the room is published in the room directory. Defaults to
    /// `false` (private).
    #[serde(default)]
    pub public: bool,
    /// Convenience default-state-events preset.
    #[serde(default)]
    pub preset: Option<RoomPresetDto>,
    /// When true, an `m.room.encryption` event is included in the room's
    /// initial state, so it is encrypted from its first transaction rather
    /// than via a later, racier `enable_encryption` call.
    #[serde(default)]
    pub encrypted: bool,
}

impl From<CreateRoomRequestDto> for CreateRoomRequest {
    fn from(dto: CreateRoomRequestDto) -> Self {
        CreateRoomRequest {
            name: dto.name,
            topic: dto.topic,
            invite: dto.invite,
            is_direct: dto.is_direct,
            public: dto.public,
            preset: dto.preset.map(Into::into),
            encrypted: dto.encrypted,
        }
    }
}

/// Response for the four room-entry mutations (`join`/`knock`/`create_room`/
/// `create_dm`; ADR 0068 M19c): the resulting room's id.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomEntryResultDto {
    pub room_id: String,
}

/// Request body for setting a room's name (`PUT …/rooms/{room_id}/name`;
/// ADR 0068 M19d). An empty `name` clears it — the SDK has no separate
/// "remove" primitive for name/topic (unlike avatar).
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRoomNameRequest {
    pub name: String,
}

/// Request body for setting a room's topic (`PUT …/rooms/{room_id}/topic`;
/// ADR 0068 M19d). An empty `topic` clears it, same convention as
/// [`SetRoomNameRequest`].
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRoomTopicRequest {
    pub topic: String,
}

/// Request body for setting a room's avatar (`PUT …/rooms/{room_id}/avatar`;
/// ADR 0068 M19d). Takes an already-staged upload id, mirroring
/// [`SendMediaRequest`]'s `upload_id` — Axon has no route that hands a
/// client an `mxc://` URI to reference directly, so avatar-set reuses the
/// same staged-upload flow as sending media.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRoomAvatarRequest {
    /// Server-issued staged upload id returned by `POST …/media/uploads`.
    pub upload_id: Uuid,
}

/// Request body for adding or updating a room tag
/// (`PUT …/rooms/{room_id}/tags/{tag}`; ADR 0068 M19d). `tag` itself is a
/// path parameter, not part of this body — see the route handler.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetRoomTagRequest {
    /// Optional sort order among this account's tagged rooms, in `[0, 1]`
    /// per the Matrix spec's `m.tag` convention. Rejected as `400` outside
    /// that range.
    #[serde(default)]
    pub order: Option<f64>,
}

/// Request body for setting a room's power levels (`PUT
/// …/rooms/{room_id}/power_levels`; ADR 0068 M19e): role thresholds and
/// per-user levels, merged into one `m.room.power_levels` state event. A
/// field left absent leaves that level unchanged; `users` entries are
/// merged into the room's existing per-user map, not a wholesale
/// replacement of it.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct PowerLevelChangesRequest {
    #[serde(default)]
    pub ban: Option<i64>,
    #[serde(default)]
    pub invite: Option<i64>,
    #[serde(default)]
    pub kick: Option<i64>,
    #[serde(default)]
    pub redact: Option<i64>,
    #[serde(default)]
    pub events_default: Option<i64>,
    #[serde(default)]
    pub state_default: Option<i64>,
    #[serde(default)]
    pub users_default: Option<i64>,
    /// User id -> requested power level, merged into the room's existing
    /// `users` map. A user not present here keeps their current level.
    #[serde(default)]
    pub users: HashMap<String, i64>,
    /// Bypasses the self-demotion guardrail: without this, a change that
    /// would drop the caller's own resolved power level below what's
    /// needed to send another `m.room.power_levels` event is rejected as
    /// `400`, since that write would otherwise succeed and permanently
    /// strand the caller with no way to self-correct.
    #[serde(default)]
    pub acknowledge_self_demotion: bool,
}

impl From<PowerLevelChangesRequest> for PowerLevelChanges {
    fn from(dto: PowerLevelChangesRequest) -> Self {
        PowerLevelChanges {
            ban: dto.ban,
            invite: dto.invite,
            kick: dto.kick,
            redact: dto.redact,
            events_default: dto.events_default,
            state_default: dto.state_default,
            users_default: dto.users_default,
            users: dto.users,
            acknowledge_self_demotion: dto.acknowledge_self_demotion,
        }
    }
}

/// Response for `GET …/rooms/{room_id}/power_levels` (ADR 0068 M19e): the
/// room's fully resolved power levels, defaults filled in — the same
/// computation the write path uses internally for its self-demotion
/// guardrail.
#[derive(Debug, Serialize, ToSchema)]
pub struct PowerLevelsDto {
    pub ban: i64,
    pub invite: i64,
    pub kick: i64,
    pub redact: i64,
    pub events_default: i64,
    pub state_default: i64,
    pub users_default: i64,
    /// Explicit per-user levels. From room version 12 a room's creators
    /// never appear here; see `privileged_creators`.
    pub users: HashMap<String, i64>,
    /// The room's creators, who hold an infinite level from room version 12
    /// onwards and are absent from `users` (ADR 0137, issue 324). Sorted;
    /// empty for an earlier room version.
    pub privileged_creators: Vec<String>,
    /// The caller's own level, resolved with the room version's rules: use
    /// this, not `users[me] ?? users_default`, to decide what the caller may
    /// do (ADR 0137, issue 324).
    pub own_level: UserPowerLevelDto,
}

impl From<ResolvedPowerLevels> for PowerLevelsDto {
    fn from(resolved: ResolvedPowerLevels) -> Self {
        PowerLevelsDto {
            ban: resolved.ban,
            invite: resolved.invite,
            kick: resolved.kick,
            redact: resolved.redact,
            events_default: resolved.events_default,
            state_default: resolved.state_default,
            users_default: resolved.users_default,
            users: resolved.users,
            privileged_creators: resolved.privileged_creators,
            own_level: resolved.own_level.into(),
        }
    }
}

/// A user's resolved power level (ADR 0137 decision 4): a JSON number, or
/// the string `"infinite"` for a room creator from room version 12 onwards.
/// Infinite compares above every number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(untagged)]
pub enum UserPowerLevelDto {
    Level(i64),
    Infinite(InfinitePowerLevel),
}

/// The string `"infinite"`: a room creator's level from room version 12
/// onwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub enum InfinitePowerLevel {
    #[serde(rename = "infinite")]
    Infinite,
}

impl From<ResolvedUserLevel> for UserPowerLevelDto {
    fn from(level: ResolvedUserLevel) -> Self {
        match level {
            ResolvedUserLevel::Int(level) => UserPowerLevelDto::Level(level),
            ResolvedUserLevel::Infinite => {
                UserPowerLevelDto::Infinite(InfinitePowerLevel::Infinite)
            }
        }
    }
}

/// A room's own notification setting (ADR 0145 § 1): one of matrix-sdk's
/// room modes, or `default` for no rule of the room's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoomNotificationSettingDto {
    /// Every message notifies.
    All,
    /// Only mentions and keyword matches notify.
    MentionsAndKeywords,
    /// Nothing notifies.
    Mute,
    /// No rule of the room's own: the account default for its kind applies.
    /// Setting it deletes the room's user-defined push rules.
    Default,
}

impl From<RoomNotificationSettingDto> for RoomNotificationSetting {
    fn from(dto: RoomNotificationSettingDto) -> Self {
        match dto {
            RoomNotificationSettingDto::All => {
                RoomNotificationSetting::Mode(RoomNotificationMode::AllMessages)
            }
            RoomNotificationSettingDto::MentionsAndKeywords => {
                RoomNotificationSetting::Mode(RoomNotificationMode::MentionsAndKeywordsOnly)
            }
            RoomNotificationSettingDto::Mute => {
                RoomNotificationSetting::Mode(RoomNotificationMode::Mute)
            }
            RoomNotificationSettingDto::Default => RoomNotificationSetting::Default,
        }
    }
}

impl From<RoomNotificationSetting> for RoomNotificationSettingDto {
    fn from(setting: RoomNotificationSetting) -> Self {
        match setting {
            RoomNotificationSetting::Mode(mode) => match NotificationModeDto::from(mode) {
                NotificationModeDto::All => RoomNotificationSettingDto::All,
                NotificationModeDto::MentionsAndKeywords => {
                    RoomNotificationSettingDto::MentionsAndKeywords
                }
                NotificationModeDto::Mute => RoomNotificationSettingDto::Mute,
            },
            RoomNotificationSetting::Default => RoomNotificationSettingDto::Default,
        }
    }
}

/// The notification mode in force for a room (ADR 0145 § 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NotificationModeDto {
    All,
    MentionsAndKeywords,
    Mute,
}

impl From<RoomNotificationMode> for NotificationModeDto {
    fn from(mode: RoomNotificationMode) -> Self {
        match mode {
            RoomNotificationMode::AllMessages => NotificationModeDto::All,
            RoomNotificationMode::MentionsAndKeywordsOnly => {
                NotificationModeDto::MentionsAndKeywords
            }
            RoomNotificationMode::Mute => NotificationModeDto::Mute,
        }
    }
}

/// A mode an account default can hold (ADR 0145 § 1). matrix-sdk stores a
/// default as the actions of one predefined push rule, so it cannot store
/// `mute`; a request naming `mute` or `default` is a `400`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DefaultNotificationModeDto {
    All,
    MentionsAndKeywords,
}

impl From<DefaultNotificationModeDto> for DefaultNotificationMode {
    fn from(dto: DefaultNotificationModeDto) -> Self {
        match dto {
            DefaultNotificationModeDto::All => DefaultNotificationMode::AllMessages,
            DefaultNotificationModeDto::MentionsAndKeywords => {
                DefaultNotificationMode::MentionsAndKeywordsOnly
            }
        }
    }
}

impl From<DefaultNotificationMode> for DefaultNotificationModeDto {
    fn from(mode: DefaultNotificationMode) -> Self {
        match mode {
            DefaultNotificationMode::AllMessages => DefaultNotificationModeDto::All,
            DefaultNotificationMode::MentionsAndKeywordsOnly => {
                DefaultNotificationModeDto::MentionsAndKeywords
            }
        }
    }
}

/// Response for `GET`/`PUT …/rooms/{room_id}/notification-mode` (ADR 0145
/// § 1).
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomNotificationModeDto {
    /// The room's own setting, or `default`.
    pub mode: RoomNotificationSettingDto,
    /// The mode in force. For a room on `default`, the account default for
    /// the room's kind: one-to-one (exactly two members) or group, encrypted
    /// or not.
    pub effective_mode: NotificationModeDto,
}

impl From<RoomNotificationState> for RoomNotificationModeDto {
    fn from(state: RoomNotificationState) -> Self {
        RoomNotificationModeDto {
            mode: state.setting.into(),
            effective_mode: state.effective.into(),
        }
    }
}

/// Request body for `PUT …/rooms/{room_id}/notification-mode` (ADR 0145
/// § 1). Unknown fields are a `400`, so a setting this server does not know
/// is refused rather than dropped.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetRoomNotificationModeRequest {
    pub mode: RoomNotificationSettingDto,
}

/// An account default for encrypted and unencrypted rooms of one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct EncryptionDefaultsDto {
    pub encrypted: DefaultNotificationModeDto,
    pub unencrypted: DefaultNotificationModeDto,
}

/// The account's default room modes, by kind of room (ADR 0145 § 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct NotificationDefaultsDto {
    /// Rooms that do not have exactly two members.
    pub group: EncryptionDefaultsDto,
    /// Rooms with exactly two members.
    pub one_to_one: EncryptionDefaultsDto,
}

/// Response for `GET`/`PUT …/notification-settings` (ADR 0145 § 1).
// No `Debug`: keywords are private, so nothing may log them.
#[derive(Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct NotificationSettingsDto {
    pub defaults: NotificationDefaultsDto,
    /// Nothing notifies, whatever the defaults and the room modes say (the
    /// `.m.rule.master` push rule). New messages raise no notification or
    /// mention counts while this is on.
    pub all_disabled: bool,
    /// The account's notification keywords, in alphabetical order. A message
    /// containing one notifies in every room that is not muted. `*` and `?`
    /// are wildcards, and case is ignored. A keyword another client disabled,
    /// or set not to notify, is left out.
    pub keywords: Vec<String>,
}

impl From<AccountNotificationSettings> for NotificationSettingsDto {
    fn from(settings: AccountNotificationSettings) -> Self {
        let defaults = settings.defaults;
        NotificationSettingsDto {
            all_disabled: settings.all_disabled,
            keywords: settings.keywords,
            defaults: NotificationDefaultsDto {
                group: EncryptionDefaultsDto {
                    encrypted: defaults.group_encrypted.into(),
                    unencrypted: defaults.group_unencrypted.into(),
                },
                one_to_one: EncryptionDefaultsDto {
                    encrypted: defaults.one_to_one_encrypted.into(),
                    unencrypted: defaults.one_to_one_unencrypted.into(),
                },
            },
        }
    }
}

/// A change to the defaults for one kind of room. An absent field keeps its
/// default.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EncryptionDefaultsChangeRequest {
    #[serde(default)]
    pub encrypted: Option<DefaultNotificationModeDto>,
    #[serde(default)]
    pub unencrypted: Option<DefaultNotificationModeDto>,
}

/// A change to the account defaults. An absent kind keeps its defaults.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationDefaultsChangeRequest {
    #[serde(default)]
    pub group: Option<EncryptionDefaultsChangeRequest>,
    #[serde(default)]
    pub one_to_one: Option<EncryptionDefaultsChangeRequest>,
}

/// Request body for `PUT …/notification-settings` (ADR 0145 § 1): only the
/// settings named change. Unknown fields are a `400`, so a setting this server
/// does not know is refused rather than dropped.
// No `Debug`: keywords are private, so nothing may log them.
#[derive(Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetNotificationSettingsRequest {
    #[serde(default)]
    pub defaults: Option<NotificationDefaultsChangeRequest>,
    /// `true` turns off every notification for the account, mentions included,
    /// by enabling the `.m.rule.master` push rule; `false` turns them back on.
    /// The defaults and the room modes are kept and apply again then. Absent
    /// or `null` leaves it as it is.
    #[serde(default)]
    pub all_disabled: Option<bool>,
    /// Add this keyword and keep the others. Surrounding whitespace is
    /// dropped. At most 100 characters, with no control characters, slash or
    /// backslash, not starting with a period, and not made of the wildcards
    /// `*` and `?` alone. An account with 100 or more keywords cannot add
    /// another. Adding one the account has, whatever its case, changes
    /// nothing. Refused if another client used this name for a rule with a
    /// different keyword, which adding would replace.
    #[serde(default)]
    pub add_keyword: Option<String>,
    /// Remove this keyword and keep the others. It must be spelled as the
    /// server lists it, case included; one the account does not have changes
    /// nothing. Not together with `add_keyword`.
    #[serde(default)]
    pub remove_keyword: Option<String>,
}

/// The reason is a message for the client's `400`, and never repeats a
/// keyword.
impl TryFrom<SetNotificationSettingsRequest> for AccountNotificationSettingsChange {
    type Error = String;

    fn try_from(req: SetNotificationSettingsRequest) -> Result<Self, Self::Error> {
        let keyword = match (req.add_keyword, req.remove_keyword) {
            (None, None) => None,
            (Some(added), None) => Some(KeywordChange::Add(
                NewKeyword::parse(&added).map_err(|err| err.to_string())?,
            )),
            (None, Some(removed)) => Some(KeywordChange::Remove(removed)),
            (Some(_), Some(_)) => {
                return Err("add_keyword and remove_keyword cannot be used together".to_owned())
            }
        };
        let defaults = req.defaults.unwrap_or_default();
        let group = defaults.group.unwrap_or_default();
        let one_to_one = defaults.one_to_one.unwrap_or_default();
        Ok(AccountNotificationSettingsChange {
            all_disabled: req.all_disabled,
            keyword,
            defaults: NotificationDefaultsChange {
                group_encrypted: group.encrypted.map(Into::into),
                group_unencrypted: group.unencrypted.map(Into::into),
                one_to_one_encrypted: one_to_one.encrypted.map(Into::into),
                one_to_one_unencrypted: one_to_one.unencrypted.map(Into::into),
            },
        })
    }
}

/// Request body for setting this account's display name
/// (`PUT …/profile/display_name`; ADR 0068 M19f). An empty `display_name`
/// clears it, same convention as [`SetRoomNameRequest`] — the handler issues
/// the SDK's real profile-field-delete call rather than writing an empty
/// string to the homeserver.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetDisplayNameRequest {
    pub display_name: String,
}

/// Request body for setting this account's avatar (`PUT …/profile/avatar`;
/// ADR 0068 M19f). Takes an already-staged upload id, mirroring
/// [`SetRoomAvatarRequest`] — Axon has no route that hands a client an
/// `mxc://` URI to reference directly.
#[derive(Debug, Deserialize, ToSchema)]
pub struct SetAccountAvatarRequest {
    /// Server-issued staged upload id returned by `POST …/media/uploads`.
    pub upload_id: Uuid,
}

/// Response for `GET …/users/{user_id}/profile` (ADR 0068 M19f): the target
/// user's display name and avatar, either of which may be absent.
#[derive(Debug, Serialize, ToSchema)]
pub struct MatrixProfileDto {
    pub user_id: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

/// Wraps a [`MatrixProfile`] with the `user_id` it was fetched for — the
/// gateway's read only knows the profile fields, not which user id the
/// caller asked about, so the route attaches it.
impl MatrixProfileDto {
    pub(crate) fn from_profile(user_id: String, profile: MatrixProfile) -> Self {
        MatrixProfileDto {
            user_id,
            display_name: profile.display_name,
            avatar_url: profile.avatar_url,
        }
    }
}

/// Query parameters for searching a homeserver's public-room directory
/// (`GET …/directory/public_rooms`; ADR 0068 M19f). A paginated **read**, not
/// a mutation like the other M19f verbs — see `PublicRoomsSender::public_rooms`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PublicRoomsQueryDto {
    /// Search the directory of this server instead of the account's own
    /// homeserver.
    #[serde(default)]
    pub server: Option<String>,
    /// Free-text filter over room name, topic, and canonical alias.
    #[serde(default)]
    pub search_term: Option<String>,
    /// Maximum rooms to return in this page.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Pagination token from a previous page's `next_batch`.
    #[serde(default)]
    pub since: Option<String>,
}

impl From<PublicRoomsQueryDto> for axon_core::PublicRoomsQuery {
    fn from(dto: PublicRoomsQueryDto) -> Self {
        axon_core::PublicRoomsQuery {
            server: dto.server,
            search_term: dto.search_term,
            limit: dto.limit,
            since: dto.since,
        }
    }
}

/// One room in a [`PublicRoomsPageDto`].
#[derive(Debug, Serialize, ToSchema)]
pub struct PublicRoomSummaryDto {
    pub room_id: String,
    pub canonical_alias: Option<String>,
    pub name: Option<String>,
    pub topic: Option<String>,
    pub avatar_url: Option<String>,
    pub num_joined_members: u64,
    pub world_readable: bool,
    pub guest_can_join: bool,
    pub join_rule: String,
    pub room_type: Option<String>,
}

impl From<PublicRoomSummary> for PublicRoomSummaryDto {
    fn from(summary: PublicRoomSummary) -> Self {
        PublicRoomSummaryDto {
            room_id: summary.room_id,
            canonical_alias: summary.canonical_alias,
            name: summary.name,
            topic: summary.topic,
            avatar_url: summary.avatar_url,
            num_joined_members: summary.num_joined_members,
            world_readable: summary.world_readable,
            guest_can_join: summary.guest_can_join,
            join_rule: summary.join_rule,
            room_type: summary.room_type,
        }
    }
}

/// Response for `GET …/directory/public_rooms` (ADR 0068 M19f): one page of
/// public rooms plus pagination tokens.
#[derive(Debug, Serialize, ToSchema)]
pub struct PublicRoomsPageDto {
    pub chunk: Vec<PublicRoomSummaryDto>,
    pub next_batch: Option<String>,
    pub prev_batch: Option<String>,
    pub total_room_count_estimate: Option<u64>,
}

impl From<PublicRoomsPage> for PublicRoomsPageDto {
    fn from(page: PublicRoomsPage) -> Self {
        PublicRoomsPageDto {
            chunk: page.chunk.into_iter().map(Into::into).collect(),
            next_batch: page.next_batch,
            prev_batch: page.prev_batch,
            total_room_count_estimate: page.total_room_count_estimate,
        }
    }
}

/// Query parameters for staging a media upload (`POST …/media/uploads`).
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StageMediaUploadQuery {
    /// Matrix media message kind the staged bytes are intended to become.
    pub kind: MediaUploadKindDto,
    /// Original filename. The handler normalizes path-like input down to the
    /// basename before storing it.
    pub filename: String,
}

/// The Matrix message a staged upload becomes (ADR 0059, ADR 0142 section 1).
///
/// - `image` sends `m.image` and needs an `image/*` type.
/// - `video` sends `m.video` and needs a `video/*` type.
/// - `audio` sends `m.audio` and needs an `audio/*` type.
/// - `file` sends `m.file` with any type, but an `image/*`, `video/*` or
///   `audio/*` type is sent as `application/octet-stream`.
///
/// A kind that does not match the upload's type fails the send with a `400`.
/// `video` and `audio` are newer than `image` and `file`: use them only when
/// `GET /v1/capabilities` lists them in `media_upload_kinds`, because an
/// older server rejects them when staging.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MediaUploadKindDto {
    Image,
    File,
    Video,
    Audio,
}

impl From<axon_store::MediaUploadKind> for MediaUploadKindDto {
    fn from(kind: axon_store::MediaUploadKind) -> Self {
        match kind {
            axon_store::MediaUploadKind::Image => Self::Image,
            axon_store::MediaUploadKind::File => Self::File,
            axon_store::MediaUploadKind::Video => Self::Video,
            axon_store::MediaUploadKind::Audio => Self::Audio,
        }
    }
}

impl MediaUploadKindDto {
    /// Every kind this server stages, in the order `GET /v1/capabilities`
    /// lists them.
    pub const ALL: [MediaUploadKindDto; 4] = [
        MediaUploadKindDto::Image,
        MediaUploadKindDto::File,
        MediaUploadKindDto::Video,
        MediaUploadKindDto::Audio,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            MediaUploadKindDto::Image => "image",
            MediaUploadKindDto::File => "file",
            MediaUploadKindDto::Video => "video",
            MediaUploadKindDto::Audio => "audio",
        }
    }
}

/// Query parameters for the thumbnail proxy (`GET
/// …/media/{account_id}/{server_name}/{media_id}/thumbnail`).
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ThumbnailQuery {
    /// Desired width in pixels. Clamped to a fixed `[min, max]` range and
    /// snapped up to the nearest of a small set of standard sizes, rather
    /// than rejected — see `routes::media::snap_thumbnail_dimension`.
    pub width: u32,
    /// Desired height in pixels. Same clamp-and-snap as `width`.
    pub height: u32,
    /// Resizing method; defaults to `scale` (the Matrix spec default) when
    /// omitted.
    pub method: Option<ThumbnailMethodDto>,
}

/// Optional query parameters naming the event a media request is for (ADR
/// 0138 section 4). Given together, the route resolves the `mxc://` URI
/// against that one event, stored or kept from a linked-event read, and serves
/// it only if that event's content names it. Given neither, the route resolves
/// the URI as before. One without the other is a `400`.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MediaEventQuery {
    /// The room of the event the media is for. Requires `event_id`.
    pub room_id: Option<String>,
    /// The event the media is for. Requires `room_id`.
    pub event_id: Option<String>,
}

/// Wire-shape mirror of [`axon_core::media::ThumbnailMethod`] — kept separate
/// so `axon-core` stays free of `utoipa`/serde-schema concerns (same split as
/// [`MediaUploadKindDto`]).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ThumbnailMethodDto {
    Crop,
    Scale,
}

impl From<ThumbnailMethodDto> for axon_core::media::ThumbnailMethod {
    fn from(dto: ThumbnailMethodDto) -> Self {
        match dto {
            ThumbnailMethodDto::Crop => axon_core::media::ThumbnailMethod::Crop,
            ThumbnailMethodDto::Scale => axon_core::media::ThumbnailMethod::Scale,
        }
    }
}

/// A stream ticket for one video or audio object (ADR 0139 section 5): a URL
/// that a `<video>` or `<audio>` element can load without an `Authorization`
/// header.
#[derive(Debug, Serialize, ToSchema)]
pub struct StreamTicketDto {
    /// Where to load the object: `/v1/media-stream/{ticket}`. Relative, so
    /// the client resolves it against its own server base. The ticket in it is
    /// a credential for this one object and must be kept out of logs.
    pub path: String,
    /// RFC 3339: when the ticket stops working if it is not used. Each use
    /// moves this to 30 minutes after that use, never past 12 hours after
    /// issue, and never past the issuing token's own expiry. A ticket also
    /// stops working once its token is revoked or the server restarts; the
    /// route then answers `404`, and the client asks for a new one.
    pub expires_at: String,
}

/// Metadata returned after bytes have been staged successfully.
#[derive(Debug, Serialize, ToSchema)]
pub struct StagedUploadDto {
    /// Server-issued upload id used by the later send-media mutation.
    pub upload_id: Uuid,
    /// Intended Matrix media message kind.
    pub kind: MediaUploadKindDto,
    /// Normalized filename persisted with the upload.
    pub filename: String,
    /// Sanitized content type from the request, when supplied.
    pub content_type: Option<String>,
    /// Accepted byte length.
    pub size_bytes: u64,
    /// RFC 3339 expiry time for the staged upload.
    pub expires_at: String,
}

/// Lifecycle state on the wire — the constrained enum form of
/// [`axon_store::AccountState`], so the OpenAPI schema advertises the closed set
/// (`active` / `deactivated` / `deleting`) and generated clients can model it
/// exhaustively rather than seeing an open `string`. Serialize-only: unknown
/// *stored* values are still rejected at the store boundary
/// (`AccountState::from_db`), so widening the wire vocabulary can't smuggle one in.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum AccountStateDto {
    Active,
    Deactivated,
    Deleting,
}

impl From<AccountState> for AccountStateDto {
    fn from(s: AccountState) -> Self {
        match s {
            AccountState::Active => AccountStateDto::Active,
            AccountState::Deactivated => AccountStateDto::Deactivated,
            AccountState::Deleting => AccountStateDto::Deleting,
        }
    }
}

/// Sync-engine readiness on the wire (ADR 0030, issue #241) — the constrained
/// enum form of the four values `axon-sync`'s `SyncHealth` derives, so the
/// OpenAPI schema advertises the closed set and generated clients can model it
/// exhaustively. See [`AccountDto::sync_state`] for what each value means.
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum SyncStateDto {
    Connecting,
    Syncing,
    Ready,
    Offline,
}

impl From<&'static str> for SyncStateDto {
    fn from(s: &'static str) -> Self {
        match s {
            "syncing" => SyncStateDto::Syncing,
            "ready" => SyncStateDto::Ready,
            "offline" => SyncStateDto::Offline,
            // "connecting", and defensively any value this crate's `SyncStateProvider`
            // port wasn't supposed to produce — connecting is the only state a
            // client should never block on.
            _ => SyncStateDto::Connecting,
        }
    }
}

/// SDK `BackupState` on the wire (ADR 0098). Closed enum; not inferred from
/// `verified` or `RecoveryState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupStateDto {
    Unknown,
    Creating,
    Enabling,
    Resuming,
    Enabled,
    Downloading,
    Disabling,
}

/// SDK `RecoveryState` on the wire (ADR 0098). Must not be treated as
/// "megolm keys are in backup."
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryStateDto {
    Unknown,
    Enabled,
    Disabled,
    Incomplete,
}

/// What this recover / enable-backup request did about megolm backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupActionDto {
    /// Import connected this device to an existing HS backup (4S had the key).
    Joined,
    /// This request created an HS backup (none existed) and exported
    /// `m.megolm_backup.v1` into existing 4S.
    Enabled,
    /// This device has a local backup key (`are_enabled`) but 4S still lacks
    /// `m.megolm_backup.v1`. Retry enable (export-only).
    ExportPending,
    /// 4S import / CS succeeded; create or export failed. Retry
    /// `POST .../backup/enable`. Recover is still 200.
    Failed,
    /// This device was already `BackupState::Enabled` and 4S already had the
    /// megolm secret; we only kicked a bounded upload wait.
    AlreadyUploading,
}

/// Live megolm-backup observation. Orthogonal to `verified` (ADR 0098).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct BackupSnapshotDto {
    /// Homeserver has a backup version.
    /// `null` if we did not ask (deactivated/deleting) or the bounded probe
    /// failed. GET uses the SDK's cached `exists_on_server()` — another
    /// client creating backup can leave this stale until enable/recover
    /// re-fetches.
    pub exists_on_server: Option<bool>,
    /// This device has a local backup decryption key + version and can upload.
    pub this_device_uploading: bool,
    pub backup_state: BackupStateDto,
    /// Must not be treated as "megolm keys are in backup."
    pub recovery_state: RecoveryStateDto,
}

impl BackupSnapshotDto {
    /// Deactivated / deleting / unknown / failed-probe shape: no homeserver
    /// call, never a stale `this_device_uploading: true`.
    pub fn unknown() -> Self {
        Self {
            exists_on_server: None,
            this_device_uploading: false,
            backup_state: BackupStateDto::Unknown,
            recovery_state: RecoveryStateDto::Unknown,
        }
    }
}

/// An account in the lifecycle read API (`GET /v1/accounts`,
/// `GET /v1/accounts/{account_id}`). The encrypted access token is deliberately
/// absent — only public lifecycle facts are exposed, never a secret.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccountDto {
    /// Stable Axon account id.
    pub account_id: Uuid,
    /// Full Matrix user ID, e.g. `@alice:example.org`.
    pub user_id: String,
    /// Homeserver base URL.
    pub homeserver_url: String,
    /// Device ID of axon's current session, once it has logged in.
    pub device_id: Option<String>,
    /// Lifecycle state. The list endpoint returns `active` and `deactivated`
    /// accounts; a by-id read can return any state.
    pub state: AccountStateDto,
    /// Whether axon's own device is currently cross-signed (orthogonal to
    /// `state`), derived from the SDK and kept fresh by the verification watcher
    /// (ADR 0026): `false` for a fresh/unverified device, `true` once
    /// `recover`/`verify` has cross-signed it. Kept nullable on the wire for
    /// forward-compatibility, but currently always present.
    pub verified: Option<bool>,
    /// Whether Axon's device still needs to be cross-signed after a master-key
    /// replacement (ADR 0136). The first observed identity establishes the baseline.
    /// Updates are pushed on `/v1/ws` as `account.own_identity_changed`.
    /// Current servers always send this field. Treat it as false when absent on
    /// an older server.
    #[schema(required = false)]
    pub own_identity_changed: bool,
    /// Whether this account excludes devices that have not been cross-signed (ADR 0136).
    /// Current servers always send this field. Treat it as false when absent on an older server.
    #[schema(required = false)]
    pub exclude_insecure_devices: bool,
    /// Sync-engine readiness (ADR 0030, issue #241): whether mutations to this
    /// account are currently reliable. `"connecting"` before the SDK client/
    /// session is up (including for an account with no supervised sync task,
    /// e.g. `deactivated`); `"syncing"` once the sync service is running but
    /// before its first cycle completes, when a send may block for a while;
    /// `"ready"` once that first cycle has completed; `"offline"` while the
    /// sync service is retrying a lost homeserver connection. Also pushed live
    /// on transition as an `account.sync_state` `/v1/ws` frame.
    pub sync_state: SyncStateDto,
    /// Live megolm-backup observation (ADR 0098), orthogonal to `verified`.
    /// Always present; `exists_on_server` is nullable when the probe was
    /// skipped or failed. GET uses a cached homeserver answer that may lag
    /// another client's backup creation.
    pub backup: BackupSnapshotDto,
    /// The largest media upload this account can stage (ADR 0143 section 6).
    /// `POST …/media/uploads` refuses a larger body with `413`. Absent on a
    /// server that predates the field, in which case a client keeps its own
    /// fallback limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(required = false, nullable = false)]
    pub media_upload_limit: Option<MediaUploadLimitDto>,
    /// When the homeserver ended this account's session, RFC 3339 (ADR 0154).
    /// Set only on a `deactivated` account that Axon signed out because the
    /// homeserver no longer accepts its session, for example after its device
    /// was deleted from another client. `null` after an ordinary logout, and
    /// again once the account signs in. A client uses it to say why the
    /// account is signed out and to offer signing in again. Changes to it are
    /// pushed on `/v1/ws` as `account.state_changed`.
    /// Current servers always send this field. Treat it as null when absent on
    /// an older server.
    #[schema(required = false)]
    pub session_rejected_at: Option<String>,
    /// Row creation time, RFC 3339.
    pub created_at: String,
    /// Last update time, RFC 3339.
    pub updated_at: String,
}

/// An account's effective media upload limit (`AccountDto.media_upload_limit`,
/// ADR 0143 section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct MediaUploadLimitDto {
    /// The largest upload, in bytes, that Axon stages for this account: the
    /// lower of the server's `media.max_upload_bytes` and the homeserver's
    /// `m.upload.size`, or `media.max_upload_bytes` alone when
    /// `homeserver_max_bytes` is `null`. It can change between reads.
    pub max_bytes: u64,
    /// The homeserver's `m.upload.size`, in bytes, as this account's Matrix
    /// client can use it: when the homeserver raised its limit after the
    /// client first uploaded, the client keeps refusing above the old one
    /// until it is rebuilt, and this is that old one. `null` when it is
    /// unknown, for example because the homeserver did not answer, has not
    /// been asked yet, or does not report one. Axon then applies only its own
    /// cap, and the homeserver may still refuse an upload below `max_bytes`.
    /// Always sent, so `null` is distinct from an absent field.
    #[schema(required = true)]
    pub homeserver_max_bytes: Option<u64>,
}

impl From<crate::upload_limit::UploadLimit> for MediaUploadLimitDto {
    fn from(limit: crate::upload_limit::UploadLimit) -> Self {
        Self {
            max_bytes: limit.max_bytes,
            homeserver_max_bytes: limit.homeserver_max_bytes,
        }
    }
}

impl AccountDto {
    /// Build the DTO from a stored row plus its live sync-engine readiness
    /// (ADR 0030) and megolm-backup snapshot (ADR 0098). Neither is a stored
    /// column — they're read from ports at request time — so every
    /// construction site supplies them explicitly rather than risk a stale
    /// default value. `media_upload_limit` is `None` when the server
    /// advertises no limit.
    pub fn from_account(
        a: Account,
        sync_state: SyncStateDto,
        backup: BackupSnapshotDto,
        media_upload_limit: Option<MediaUploadLimitDto>,
    ) -> Self {
        AccountDto {
            account_id: a.account_id,
            user_id: a.user_id,
            homeserver_url: a.homeserver_url,
            device_id: a.device_id,
            state: a.state.into(),
            // Surface the derived cross-signing state (ADR 0026). Kept `Option`
            // for wire stability; populated from the persisted column.
            verified: Some(a.verified),
            own_identity_changed: a.own_identity_changed,
            exclude_insecure_devices: a.exclude_insecure_devices,
            sync_state,
            backup,
            media_upload_limit,
            session_rejected_at: a.session_rejected_at.map(|at| at.to_rfc3339()),
            created_at: a.created_at.to_rfc3339(),
            updated_at: a.updated_at.to_rfc3339(),
        }
    }
}

/// Request body for runtime login (`POST /v1/accounts/login`). Adds or
/// reactivates a Matrix account keyed by its Matrix `username`. The
/// password is used once to authenticate and is never stored or echoed back.
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginRequest {
    /// Homeserver base URL, e.g. `https://matrix.example.org`. Optional: when
    /// omitted, the server discovers it from the user ID's server name via
    /// `.well-known/matrix/client` (falling back to `https://<server name>`).
    /// Supply it explicitly to skip discovery (e.g. `http://localhost:8008`
    /// for a local dev homeserver).
    pub homeserver_url: Option<String>,
    /// Full Matrix user ID, e.g. `@alice:example.org`. A user ID written with
    /// the homeserver's hostname as its domain (`@alice:matrix.example.org`)
    /// is rejected with a 400 whose message suggests the canonical spelling.
    pub username: String,
    /// Account password. Consumed once at login; never persisted.
    pub password: String,
}

/// Request body for importing an existing session (`POST
/// /v1/accounts/import`). Adopts a Matrix `access_token` axon didn't mint
/// itself — issued by another client, or belonging to an SSO-only account with
/// no password — as a runtime account keyed by Matrix `username`. Both secrets
/// are used once to establish and validate the session and are never stored or
/// echoed back; only the resulting encrypted token is persisted (as with a
/// fresh login).
#[derive(Debug, Deserialize, ToSchema)]
pub struct ImportTokenRequest {
    /// Homeserver base URL, e.g. `https://matrix.example.org`. Required: unlike
    /// [`LoginRequest`], there is no MXID-based discovery for a token.
    pub homeserver_url: String,
    /// Full Matrix user ID, e.g. `@alice:example.org`.
    pub username: String,
    /// The existing Matrix access token to adopt.
    pub access_token: String,
    /// The device ID the access token belongs to.
    pub device_id: String,
}

/// Request body for recovery-key key acquisition
/// (`POST /v1/accounts/{account_id}/recover`). The Secure-Storage (4S) recovery
/// key imports the account's megolm key backup + cross-signing keys, self-verifies
/// axon's device, and unlocks stored UTDs. When 4S has cross-signing but the
/// homeserver has no megolm backup, recover auto-enables backup and exports
/// `m.megolm_backup.v1` into the existing 4S (ADR 0098). Like the login
/// password it is a crown-jewel secret: used once to recover and **never
/// persisted** or echoed back.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RecoverRequest {
    /// The account's Secure-Storage (4S) recovery key.
    pub recovery_key: String,
}

/// Flattened recover 200 body (ADR 0098): `AccountDto` at the top level so
/// existing clients keep reading `data.account_id` / `data.verified`, plus
/// sibling honesty fields.
#[derive(Debug, Serialize, ToSchema)]
pub struct RecoverResponseDto {
    #[serde(flatten)]
    pub account: AccountDto,
    pub redecrypt: RedecryptUtdsResponse,
    pub backup_action: BackupActionDto,
}

/// Request body for originating or joining megolm key backup
/// (`POST /v1/accounts/{account_id}/backup/enable`). `recovery_key` is
/// required for create-new, export-only, and crash-resume replace; omitting
/// it is kick-upload only. Consumed once, never persisted, never logged.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EnableBackupRequest {
    /// The account's Secure-Storage (4S) recovery key. Required when 4S
    /// export is needed; omit to kick an already-enabled upload.
    #[serde(default)]
    pub recovery_key: Option<String>,
}

/// Flattened enable-backup 200 body: `AccountDto` plus what this request did.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnableBackupResponseDto {
    #[serde(flatten)]
    pub account: AccountDto,
    pub backup_action: BackupActionDto,
}

/// Result of an explicit UTD re-decryption retry.
#[derive(Debug, Serialize, ToSchema)]
pub struct RedecryptUtdsResponse {
    /// Pending UTD rows selected at the start of the retry.
    pub selected: usize,
    /// Selected rows that reached a re-decryption attempt.
    pub attempted: usize,
    /// Rows successfully back-filled with decrypted content.
    pub decrypted: usize,
    /// Selected rows that are still UTDs after the retry.
    pub still_pending: usize,
    /// Whether the server stopped waiting before the retry completed.
    /// Manual redecrypt: 10-minute cap or logout cancel. Recover: 30-second
    /// under-lock cap.
    pub timed_out: bool,
}

impl From<crate::lifecycle::RedecryptUtdsStats> for RedecryptUtdsResponse {
    fn from(stats: crate::lifecycle::RedecryptUtdsStats) -> Self {
        Self {
            selected: stats.selected,
            attempted: stats.attempted,
            decrypted: stats.decrypted,
            still_pending: stats.still_pending,
            timed_out: stats.timed_out,
        }
    }
}

impl From<crate::lifecycle::BackupAction> for BackupActionDto {
    fn from(action: crate::lifecycle::BackupAction) -> Self {
        match action {
            crate::lifecycle::BackupAction::Joined => Self::Joined,
            crate::lifecycle::BackupAction::Enabled => Self::Enabled,
            crate::lifecycle::BackupAction::ExportPending => Self::ExportPending,
            crate::lifecycle::BackupAction::Failed => Self::Failed,
            crate::lifecycle::BackupAction::AlreadyUploading => Self::AlreadyUploading,
        }
    }
}

/// Request body for starting a SAS verification
/// (`POST /v1/accounts/{account_id}/verify`). Names the verification target:
/// either a `device_id` — one of the user's own trusted devices
/// (self-verification) — or a `user_id` — another user's identity (cross-user
/// verification, ADR 0040). Exactly one must be provided.
#[derive(Debug, Deserialize, ToSchema)]
pub struct StartVerifyRequest {
    /// The user ID of another user to verify (cross-user verification).
    #[serde(default)]
    pub user_id: Option<String>,
    /// The device ID of the trusted device to verify against (self-verification).
    #[serde(default)]
    pub device_id: Option<String>,
}

/// Response body for starting a SAS verification: the new flow's transaction id,
/// which keys every subsequent read (`GET …/verify/{flow_id}`), op
/// (`…/confirm`, `…/cancel`), and `verification.*` WS frame.
#[derive(Debug, Serialize, ToSchema)]
pub struct StartVerifyResponse {
    /// The verification transaction id.
    pub flow_id: String,
}

/// The stage of a SAS verification flow on the wire.
#[derive(Debug, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowStageDto {
    /// A verification was requested; awaiting the peer.
    Requested,
    /// The peer is ready; SAS not yet computed.
    Ready,
    /// Keys exchanged — the SAS is ready to compare.
    KeysExchanged,
    /// This side has confirmed; awaiting the peer's MAC.
    Confirmed,
    /// Completed successfully; the device is now cross-signed.
    Done,
    /// Cancelled (timeout, mismatch, or either side cancelling).
    Cancelled,
}

impl From<crate::verification::FlowStage> for FlowStageDto {
    fn from(stage: crate::verification::FlowStage) -> Self {
        use crate::verification::FlowStage;
        match stage {
            FlowStage::Requested => FlowStageDto::Requested,
            FlowStage::Ready => FlowStageDto::Ready,
            FlowStage::KeysExchanged => FlowStageDto::KeysExchanged,
            FlowStage::Confirmed => FlowStageDto::Confirmed,
            FlowStage::Done => FlowStageDto::Done,
            FlowStage::Cancelled => FlowStageDto::Cancelled,
        }
    }
}

/// One SAS emoji: the symbol and its short English description.
#[derive(Debug, Serialize, ToSchema)]
pub struct EmojiDto {
    /// The emoji character(s).
    pub symbol: String,
    /// The emoji's short English name.
    pub description: String,
}

/// A verification flow's replayable state (`GET …/verify` /
/// `GET …/verify/{flow_id}`). `emoji`/`decimals` are `null` until keys are
/// exchanged; `cancel_reason` is `null` unless the flow was cancelled.
#[derive(Debug, Serialize, ToSchema)]
pub struct FlowDto {
    /// The verification transaction id.
    pub flow_id: String,
    /// The user being verified — the account's own user id for self-verification,
    /// or the peer's user id for cross-user verification (ADR 0040).
    pub user_id: String,
    /// The other device in the flow for self-verification. `null` for cross-user
    /// verification, which targets a user identity rather than one known device.
    pub device_id: Option<String>,
    /// The flow's current stage.
    pub stage: FlowStageDto,
    /// SAS emoji to compare, once keys are exchanged.
    pub emoji: Option<Vec<EmojiDto>>,
    /// SAS decimal triple, the alternative to the emoji.
    pub decimals: Option<[u16; 3]>,
    /// The cancel reason, for a cancelled flow.
    pub cancel_reason: Option<String>,
    /// Whether the other side made this request and it waits for
    /// `POST …/verify/{flow_id}/accept`. Offer the choice to the user: the request
    /// can also be accepted on another of their devices.
    pub needs_accept: bool,
}

impl From<crate::verification::FlowSummary> for FlowDto {
    fn from(f: crate::verification::FlowSummary) -> Self {
        FlowDto {
            flow_id: f.flow_id,
            user_id: f.target_user_id,
            device_id: f.target_device_id,
            stage: f.stage.into(),
            emoji: f.emoji.map(|pairs| {
                pairs
                    .into_iter()
                    .map(|(symbol, description)| EmojiDto {
                        symbol,
                        description,
                    })
                    .collect()
            }),
            decimals: f.decimals.map(|(a, b, c)| [a, b, c]),
            cancel_reason: f.cancel_reason,
            needs_accept: f.needs_accept,
        }
    }
}

/// One page of a room or thread timeline with an optional cursor for an older page.
#[derive(Debug, Serialize, ToSchema)]
pub struct TimelinePage {
    /// The page of events, newest first.
    pub events: Vec<EventDto>,
    /// Opaque cursor for the next (older) page. This is `null` at the end of
    /// backward paging and on every room timeline read using `after_event_id`.
    pub next_cursor: Option<String>,
    /// Placement for imported portal history, present when display ordering
    /// is requested and the room's setup events are available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portal_history: Option<PortalHistoryDto>,
}

/// In ascending display order, events stamped before `created_ts` follow
/// events stamped from `created_ts` through `bridge_ts` (both inclusive).
/// Each group keeps its usual timestamp and arrival-order tiebreaker.
#[derive(Debug, Serialize, ToSchema)]
pub struct PortalHistoryDto {
    pub created_ts: i64,
    pub bridge_ts: i64,
}

impl From<axon_store::PortalHistory> for PortalHistoryDto {
    fn from(history: axon_store::PortalHistory) -> Self {
        Self {
            created_ts: history.created_ts,
            bridge_ts: history.bridge_ts,
        }
    }
}

/// One hit in the `GET /v1/search` response (M9b): the hydrated event plus its
/// BM25 relevance score. The event is the resolved read-API view (latest edited
/// body, redaction-masked), the same shape every other event endpoint returns.
#[derive(Debug, Serialize, ToSchema)]
pub struct SearchResultDto {
    /// The matching event, hydrated from the store.
    pub event: EventDto,
    /// BM25 relevance score (higher is more relevant).
    pub score: f32,
}

/// One page of search results (M9b): the ranked hits, the total match count
/// across all pages, and the cursor to fetch the next page. `next_cursor` is
/// `null` when the last page has been reached.
#[derive(Debug, Serialize, ToSchema)]
pub struct SearchPage {
    /// The hits on this page, most relevant first.
    pub results: Vec<SearchResultDto>,
    /// Total number of matching events across all pages.
    pub total: usize,
    /// Opaque cursor for the next page, or `null` at the end.
    pub next_cursor: Option<String>,
}

/// Server status (`GET /v1/status`, M10): the backfill engine's disk-space health
/// plus per-account backfill progress, and the running build's identity.
#[derive(Debug, Serialize, ToSchema)]
pub struct StatusDto {
    /// History-backfill engine status.
    pub backfill: BackfillStatusDto,
    /// Holes that limited syncs left in stored room history, and their filling
    /// (ADR 0140).
    pub history_gaps: HistoryGapsStatusDto,
    /// The one-time pass that re-reads each room's stored history to repair
    /// holes from before they were recorded (ADR 0140 decision 4).
    pub history_verify: HistoryVerifyStatusDto,
    /// The running binary's build identity.
    pub build: BuildInfoDto,
    /// Per-account sync-service status.
    pub sync: Vec<AccountSyncStatusDto>,
    /// Each homeserver's load gate for axon's background requests (ADR 0122).
    pub homeservers: Vec<HomeserverGateDto>,
    /// The management API's availability (ADR 0109).
    pub management: ManagementStatusDto,
    /// Which push providers loaded key material (ADR 0113).
    pub push: PushStatusDto,
}

/// Whether this server serves `/v1/management/*`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManagementStatusDto {
    /// False when the operator set `[server] management_api = false`; every
    /// management route then answers `403 management_disabled`, and a client
    /// should hide its management UI rather than probe.
    pub enabled: bool,
}

/// Whether this process loaded a provider key (`GET /v1/status`, ADR 0113).
/// True is key material, not "a device is registered". Registration still
/// succeeds when the flag is false.
#[derive(Debug, Serialize, ToSchema)]
pub struct PushStatusDto {
    /// An APNs auth key was loaded at startup.
    pub apns: bool,
    /// An FCM service-account key was loaded at startup.
    pub fcm: bool,
}

/// A device push registration (`PUT /v1/push/registrations`).
/// The device token is not in the response.
#[derive(Debug, Serialize, ToSchema)]
pub struct PushRegistrationDto {
    /// Stable id, used to delete the registration.
    pub id: Uuid,
    /// `apns` or `fcm`.
    pub provider: String,
    /// What a later send may put in the banner: `activity`,
    /// `sender_and_room`, or `preview`.
    pub disclosure: String,
    /// `sandbox` or `production` for APNs. Null for FCM.
    pub environment: Option<String>,
    /// Whether APNs sends carry the instance unread total as the icon badge
    /// (ADR 0129). Stored for FCM too; only APNs reads it.
    pub badge: bool,
}

/// Body of `PUT /v1/push/registrations`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PutPushRegistrationRequest {
    /// `apns` or `fcm`. Any other value, including `webpush`, is
    /// `push_provider_unsupported`.
    pub provider: String,
    /// The APNs device token or the FCM registration token.
    /// Empty, or longer than 4096 bytes, is rejected before a write.
    pub token: String,
    /// `activity`, `sender_and_room`, or `preview`. Required, so an omitted
    /// field cannot land on `preview`.
    pub disclosure: String,
    /// `sandbox` or `production` for APNs. Omit for FCM.
    #[serde(default)]
    pub environment: Option<String>,
    /// Send the instance unread total as the app icon badge (ADR 0129).
    /// APNs only; FCM stores it and ignores it. Omitted is `false`, and every
    /// `PUT` writes it, so a repeat that omits it turns the badge off.
    #[serde(default)]
    pub badge: bool,
}

/// An upstream sign-in identity bound to this instance's owner
/// (`GET /v1/management/oauth/identities`). The provider's opaque subject is
/// deliberately not exposed: it identifies nothing to a person, and `id` is
/// what the API addresses an identity by.
#[derive(Debug, Serialize, ToSchema)]
pub struct OauthIdentityDto {
    /// Stable id, used to unbind the identity.
    pub id: Uuid,
    /// The upstream provider: `"apple"`, `"google"` or `"microsoft"`.
    pub provider: String,
    /// The email the provider reported when the identity was bound, if any.
    /// A label for the owner, never proof of ownership.
    pub email: Option<String>,
    /// When the identity was bound, RFC 3339.
    pub linked_at: String,
    /// Whether the calling session signed in with this identity. Unbinding it
    /// ends that session.
    pub current: bool,
    /// Whether a sign-in with this identity is currently possible: OAuth is
    /// enabled and so is this identity's provider. False means the identity is
    /// bound but cannot produce a session.
    pub sign_in_available: bool,
}

impl OauthIdentityDto {
    pub(crate) fn new(
        identity: axon_store::OauthIdentity,
        caller: &crate::auth::AuthedToken,
        sign_in_providers: &[String],
    ) -> Self {
        Self {
            current: caller.oauth_identity_id == Some(identity.id),
            sign_in_available: sign_in_providers.contains(&identity.provider),
            id: identity.id,
            provider: identity.provider,
            email: identity.email,
            linked_at: identity.linked_at.to_rfc3339(),
        }
    }
}

/// A bearer token as the management API lists it
/// (`GET /v1/management/tokens`). Never the secret: only its hash is stored,
/// and a token is shown once, when it is minted.
#[derive(Debug, Serialize, ToSchema)]
pub struct ManagementTokenDto {
    /// Stable id, used to revoke the token.
    pub id: Uuid,
    /// The label it was minted with. An OAuth session's is generated.
    pub label: String,
    /// When it was minted, RFC 3339.
    pub created_at: String,
    /// When it last authenticated a request, RFC 3339; null if never.
    pub last_used_at: Option<String>,
    /// When it was revoked, RFC 3339; null while it has not been.
    pub revoked_at: Option<String>,
    /// When it stops working, RFC 3339; null for a token that never expires.
    /// A non-null value marks an OAuth session's access token.
    pub expires_at: Option<String>,
    /// The upstream provider behind the sign-in that minted it, if any.
    pub provider: Option<String>,
    /// The bound identity it was minted for, if any. Null once that identity
    /// is unbound.
    pub oauth_identity_id: Option<Uuid>,
    /// The registered OAuth client that obtained it, if any.
    pub client_id: Option<String>,
    /// The token that minted this one through the management API; null for
    /// one minted from the command line, at setup, or by a sign-in.
    pub created_by_token_id: Option<Uuid>,
    /// Whether this is the token that made the request. Revoking it signs the
    /// caller out.
    pub current: bool,
}

impl ManagementTokenDto {
    pub(crate) fn new(token: axon_store::Token, caller: &crate::auth::AuthedToken) -> Self {
        let rfc3339 = |at: chrono::DateTime<chrono::Utc>| at.to_rfc3339();
        Self {
            current: caller.id == token.id,
            id: token.id,
            label: token.label,
            created_at: rfc3339(token.created_at),
            last_used_at: token.last_used_at.map(rfc3339),
            revoked_at: token.revoked_at.map(rfc3339),
            expires_at: token.expires_at.map(rfc3339),
            provider: token.provider,
            oauth_identity_id: token.oauth_identity_id,
            client_id: token.client_id,
            created_by_token_id: token.created_by_token_id,
        }
    }
}

/// Body of `POST /v1/management/accounts/{account_id}/history-verify`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RequeueHistoryVerifyRequest {
    /// The one room to verify again. Omitted, every room of the account with
    /// stored history is queued.
    #[serde(default)]
    pub room_id: Option<String>,
}

/// The result of `POST /v1/management/accounts/{account_id}/history-verify`.
#[derive(Debug, Serialize, ToSchema)]
pub struct RequeuedHistoryVerifyDto {
    /// Rooms queued. A room with no stored history is not, so `0` for a named
    /// room means Axon holds nothing of it to verify.
    pub rooms_queued: u64,
}

/// Body of `POST /v1/management/tokens`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintTokenRequest {
    /// What the token is for, e.g. the device that will hold it. One to 80
    /// characters after trimming, with no control characters.
    pub label: String,
}

/// A token that was just minted (`POST /v1/management/tokens`). The only
/// response that ever carries a token's secret.
#[derive(Serialize, ToSchema)]
pub struct MintedTokenDto {
    /// Stable id, used to revoke the token.
    pub id: Uuid,
    /// The label as stored.
    pub label: String,
    /// The bearer token itself. Shown this once and not recoverable: only its
    /// hash is kept.
    pub token: String,
}

/// Body of `POST /v1/management/oauth/binds`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StartBindRequest {
    /// The provider to bind an identity from: `"apple"`, `"google"` or
    /// `"microsoft"`.
    pub provider: String,
}

/// Where an identity bind stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindStatusDto {
    /// Waiting for the owner to finish signing in with the provider.
    Pending,
    /// The identity is bound.
    Completed,
    /// The bind ran out of time, was canceled, or the sign-in failed. Start a
    /// new one.
    Expired,
}

/// An identity bind (`GET /v1/management/oauth/binds/{bind_id}`).
#[derive(Debug, Serialize, ToSchema)]
pub struct BindDto {
    /// The bind's id, used to read its status.
    pub id: Uuid,
    /// The provider being bound.
    pub provider: String,
    pub status: BindStatusDto,
    /// When a still-pending bind lapses, RFC 3339. The record itself is
    /// removed some time after, and reading it then is a `404`.
    pub expires_at: String,
    /// The identity that was bound, once `status` is `completed`. Null if it
    /// has since been unbound.
    pub identity_id: Option<Uuid>,
}

impl BindDto {
    pub(crate) fn new(
        request: axon_store::BindRequest,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        // A pending row past its expiry has lapsed even though nothing has
        // rewritten its status yet; anything unrecognized is not usable.
        let status = match request.status.as_str() {
            "pending" if request.expires_at > now => BindStatusDto::Pending,
            "completed" => BindStatusDto::Completed,
            _ => BindStatusDto::Expired,
        };
        Self {
            id: request.device_code,
            provider: request.provider,
            status,
            expires_at: request.expires_at.to_rfc3339(),
            identity_id: request.oauth_identity_id,
        }
    }
}

/// A bind that was just started (`POST /v1/management/oauth/binds`).
#[derive(Debug, Serialize, ToSchema)]
pub struct StartedBindDto {
    #[serde(flatten)]
    pub bind: BindDto,
    /// The URL to open in a browser to sign in with the provider. It works
    /// once, until `expires_at`.
    pub url: String,
}

/// The running binary's build identity, mirroring the fields logged in the
/// "axon starting" startup line and reported by `axon -V`.
#[derive(Debug, Serialize, ToSchema)]
pub struct BuildInfoDto {
    pub version: String,
    pub git_hash: String,
    pub profile: String,
    pub build_time: String,
    pub rustc_version: String,
}

impl From<crate::build_info::BuildInfo> for BuildInfoDto {
    fn from(b: crate::build_info::BuildInfo) -> Self {
        BuildInfoDto {
            version: b.version,
            git_hash: b.git_hash,
            profile: b.profile,
            build_time: b.build_time,
            rustc_version: b.rustc_version,
        }
    }
}

/// One account's sync-service status (M10-adjacent). Lets a client — or an
/// operator polling `/v1/status` — tell that sync is actually running rather
/// than silently wedged, instead of only inferring it from the absence of new
/// events.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccountSyncStatusDto {
    pub account_id: Uuid,
    /// One of `"idle"`, `"running"`, `"offline"`, `"terminated"`, `"error"`.
    pub state: String,
    /// When the account last entered `state`, in epoch milliseconds.
    pub since_ms: i64,
}

impl From<crate::sync_status::AccountSyncSnapshot> for AccountSyncStatusDto {
    fn from(s: crate::sync_status::AccountSyncSnapshot) -> Self {
        let since_ms = s
            .since
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        AccountSyncStatusDto {
            account_id: s.account_id,
            state: s.state.to_owned(),
            since_ms,
        }
    }
}

/// One homeserver's load gate (ADR 0122): how many of axon's background
/// requests (backfill, upstream room probes, key-backup downloads) it admits at
/// once, and whether its circuit breaker has stopped them. In-memory state, reset
/// on restart.
#[derive(Debug, Serialize, ToSchema)]
pub struct HomeserverGateDto {
    /// The gate's key: the homeserver's base URL reduced to its origin, with the
    /// port explicit (`https://matrix.example.org:443`).
    pub homeserver: String,
    /// How many background requests may be in flight at once, counting held
    /// slots other than an excused one. `0` while the breaker is open.
    pub limit: u32,
    /// Background requests in flight.
    pub active: u32,
    /// Slots held by requests that timed out, which the homeserver may still be
    /// working on. Each is released 15 minutes after its timeout. At most one
    /// is excused: its timeout was isolated (the homeserver answered other
    /// requests meanwhile), so it does not count against `limit`, and
    /// `active + held` can exceed `limit` by one.
    pub held: u32,
    /// Requests waiting for the gate.
    pub waiting: u32,
    /// How long the longest-waiting request has waited, in milliseconds, or
    /// `null` when none is waiting.
    pub oldest_wait_ms: Option<u64>,
    /// Whether the circuit breaker is letting background requests through.
    pub breaker: HomeserverBreakerDto,
    /// When the breaker left `"closed"`, in epoch milliseconds, or `null` while
    /// it is closed.
    pub breaker_opened_at_ms: Option<i64>,
    /// While the breaker is `"open"`, the earliest time a probe may go out, in
    /// epoch milliseconds; otherwise `null`.
    pub next_probe_at_ms: Option<i64>,
}

/// A homeserver gate's circuit breaker on the wire (ADR 0122).
#[derive(Debug, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HomeserverBreakerDto {
    /// Background requests are admitted up to the limit.
    Closed,
    /// No background request is admitted until the cooldown has passed and no
    /// held slots remain.
    Open,
    /// One probe is in flight; its outcome closes or reopens the breaker.
    Probing,
}

impl From<crate::homeserver_status::HomeserverGateSnapshot> for HomeserverGateDto {
    fn from(s: crate::homeserver_status::HomeserverGateSnapshot) -> Self {
        use crate::homeserver_status::HomeserverBreakerSnapshot;
        let epoch_ms = |at: std::time::SystemTime| {
            at.duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        };
        let (breaker, opened_at, next_probe_at) = match s.breaker {
            HomeserverBreakerSnapshot::Closed => (HomeserverBreakerDto::Closed, None, None),
            HomeserverBreakerSnapshot::Open {
                opened_at,
                next_probe_at,
            } => (
                HomeserverBreakerDto::Open,
                Some(opened_at),
                Some(next_probe_at),
            ),
            HomeserverBreakerSnapshot::Probing { opened_at } => {
                (HomeserverBreakerDto::Probing, Some(opened_at), None)
            }
        };
        HomeserverGateDto {
            homeserver: s.homeserver,
            limit: s.limit,
            active: s.active,
            held: s.held,
            waiting: s.waiting,
            oldest_wait_ms: s.oldest_wait.map(|wait| wait.as_millis() as u64),
            breaker,
            breaker_opened_at_ms: opened_at.map(epoch_ms),
            next_probe_at_ms: next_probe_at.map(epoch_ms),
        }
    }
}

/// The history-backfill engine's status (M10). Backfill grows storage unbounded
/// ("to room start"), so it pauses when free space is low; live sync is never
/// paused.
#[derive(Debug, Serialize, ToSchema)]
pub struct BackfillStatusDto {
    /// Whether backfill is currently paused because free disk space is low.
    pub paused: bool,
    /// Why backfill is paused, or `null` when it is not paused. Currently only
    /// `"low_disk"`.
    pub reason: Option<String>,
    /// Free bytes on the guarded filesystem, read live.
    pub free_bytes: u64,
    /// Per-account backfill progress, so a client can tell whether history backfill
    /// is still running or done.
    pub accounts: Vec<AccountBackfillDto>,
    /// False when progress could not be read; an empty list then means unavailable.
    pub progress_available: bool,
}

/// Holes that limited sliding-sync responses left in stored room history, across
/// every account, and how many events filling them has recovered (ADR 0140).
/// The backfill task pages them ahead of ordinary backfill, whether or not
/// backfill is enabled.
#[derive(Debug, Serialize, ToSchema)]
pub struct HistoryGapsStatusDto {
    /// Holes not yet closed, including parked ones and ones awaiting their
    /// batch.
    pub open: i64,
    /// Of those, holes parked after repeated failures: they are retried only
    /// about once a day (ADR 0121).
    pub parked: i64,
    /// Of those, holes whose limited batch has not been stored yet, so they
    /// cannot yet be told apart from a room's first window.
    pub awaiting_batch: i64,
    /// Events that filling holes stored since the server started.
    pub events_recovered: u64,
    /// False when the hole counts could not be read; they are then zero.
    pub available: bool,
}

/// The one-time pass that re-reads each joined room's stored history against
/// the homeserver and stores what is missing, across every account (ADR 0140
/// decision 4). It runs on its own after an upgrade; `rooms_pending` reaching
/// zero means it is done. Rooms that keep failing are parked and retried about
/// once a day, so `rooms_pending` equal to `rooms_parked` means it is done but
/// for those.
#[derive(Debug, Serialize, ToSchema)]
pub struct HistoryVerifyStatusDto {
    /// Joined rooms whose history has not been verified yet.
    pub rooms_pending: i64,
    /// Of those, rooms waiting for a hole in their newest history to be
    /// filled first.
    pub rooms_held: i64,
    /// Of those, rooms parked after repeated failures (ADR 0121): retried
    /// only about once a day.
    pub rooms_parked: i64,
    /// Of the complete rooms, those whose walk was closed after repeated
    /// timeouts, without reaching its end. The homeserver was most likely
    /// fetching their history over federation. The management action queues
    /// them again.
    pub rooms_timed_out: i64,
    /// Rooms with stored history that the account is not in. They are
    /// verified if the account rejoins them.
    pub rooms_not_joined: i64,
    /// Rooms whose history has been verified.
    pub rooms_complete: i64,
    /// Events the pass found missing and stored. Non-zero is evidence that
    /// history was lost before this server recorded holes.
    pub events_recovered: i64,
    /// False when the counts could not be read; they are then zero.
    pub available: bool,
}

impl HistoryVerifyStatusDto {
    /// Assemble from the store's counts, `None` when unreadable.
    pub fn new(counts: Option<axon_store::HistoryVerifyCounts>) -> Self {
        let available = counts.is_some();
        let counts = counts.unwrap_or_default();
        HistoryVerifyStatusDto {
            rooms_pending: counts.rooms_pending,
            rooms_held: counts.rooms_held,
            rooms_parked: counts.rooms_parked,
            rooms_timed_out: counts.rooms_timed_out,
            rooms_not_joined: counts.rooms_not_joined,
            rooms_complete: counts.rooms_complete,
            events_recovered: counts.events_recovered,
            available,
        }
    }
}

impl HistoryGapsStatusDto {
    /// Assemble from the store's counts (`None` when unreadable) and the
    /// engine's recovered-event counter.
    pub fn new(counts: Option<axon_store::HistoryGapCounts>, events_recovered: u64) -> Self {
        let available = counts.is_some();
        let counts = counts.unwrap_or_default();
        HistoryGapsStatusDto {
            open: counts.open,
            parked: counts.parked,
            awaiting_batch: counts.awaiting_batch,
            events_recovered,
            available,
        }
    }
}

/// One account's backfill progress (M10).
#[derive(Debug, Serialize, ToSchema)]
pub struct AccountBackfillDto {
    /// The account.
    pub account_id: Uuid,
    /// Total events stored for the account.
    pub events: i64,
    /// Currently-joined rooms with any stored events.
    pub rooms_total: i64,
    /// Of those, how many are backfilled to the room's start.
    pub rooms_backfilled: i64,
    /// Of those, how many backfill has parked after repeated failures: they are
    /// retried only about once a day (ADR 0121).
    pub rooms_parked: i64,
    /// Whether every joined room is fully backfilled (nothing left to fetch).
    pub complete: bool,
}

impl From<axon_store::AccountBackfillProgress> for AccountBackfillDto {
    fn from(p: axon_store::AccountBackfillProgress) -> Self {
        AccountBackfillDto {
            account_id: p.account_id,
            events: p.events_total,
            rooms_total: p.rooms_total,
            rooms_backfilled: p.rooms_backfilled,
            rooms_parked: p.rooms_parked,
            complete: p.rooms_total > 0 && p.rooms_backfilled == p.rooms_total,
        }
    }
}

impl BackfillStatusDto {
    /// Assemble from the disk snapshot (port) and the per-account progress (store).
    pub fn new(
        snapshot: crate::backfill::BackfillStatusSnapshot,
        accounts: Vec<axon_store::AccountBackfillProgress>,
    ) -> Self {
        BackfillStatusDto {
            paused: snapshot.paused_low_disk,
            reason: snapshot.paused_low_disk.then(|| "low_disk".to_owned()),
            free_bytes: snapshot.free_bytes,
            accounts: accounts.into_iter().map(AccountBackfillDto::from).collect(),
            progress_available: true,
        }
    }
}

/// One emoji's tally in the `GET …/events/{event_id}/reactions` response (M8).
/// The response body is a JSON object keyed by emoji — `{ "👍": { … }, "❤️":
/// { … } }` — with this as each value, resolved over the event's reactions
/// regardless of pagination (issue #22 Option A; the store hard-caps a pathological
/// event at the oldest 1000 distinct `(sender, key)` pairs).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ReactionDto {
    /// Optional custom-image name from MSC4027 `shortcode` or
    /// `com.beeper.reaction.shortcode` in the original reaction content.
    /// At most 100 UTF-8 bytes before trimming, with no C0/C1 controls.
    /// ECMAScript-compatible whitespace is trimmed; whitespace-only names
    /// are omitted. Validation does not depend on the database locale.
    /// Among retained deduplicated reactions, the oldest valid label by
    /// `(origin_ts, event_id)` wins; absent when no valid label is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcode: Option<String>,
    /// Distinct senders who reacted with this key (a `(sender, key)` duplicate
    /// counts once).
    pub count: i64,
    /// Whether this Axon account's own user is among the senders.
    pub me: bool,
    /// The distinct Matrix user ids that reacted with this key.
    pub senders: Vec<String>,
    /// The account user's own reaction event ids for this key — the events a
    /// client redacts (`DELETE …/rooms/{room_id}/events/{event_id}`) to withdraw
    /// the reaction. Empty unless `me` is true. Exposed because the collapsed
    /// timeline strips the raw `m.reaction` rows, so a client can no longer
    /// recover these ids by scanning events itself.
    #[serde(default)]
    pub my_event_ids: Vec<String>,
}

impl From<ReactionTally> for ReactionDto {
    fn from(t: ReactionTally) -> Self {
        ReactionDto {
            shortcode: t.shortcode,
            count: t.count,
            me: t.me,
            senders: t.senders,
            my_event_ids: t.my_event_ids,
        }
    }
}

/// One thread in the `GET …/rooms/{room_id}/threads` response (M8): a thread root
/// with its reply count and latest reply. The root event itself is fetched via
/// the single-event endpoint; the members are paged via the thread timeline.
#[derive(Debug, Serialize, ToSchema)]
pub struct ThreadSummaryDto {
    /// The `event_id` of the thread root (the event the members relate to).
    pub root_event_id: String,
    /// Number of actual-message thread members: redacted members and any
    /// (illegitimate) state-event members are excluded.
    pub reply_count: i64,
    /// The `event_id` of the most recent thread member, or `null` if none.
    pub latest_reply_event_id: Option<String>,
    /// `origin_server_ts` of the most recent member in milliseconds, or `null`.
    pub latest_reply_ts: Option<i64>,
}

impl From<ThreadSummary> for ThreadSummaryDto {
    fn from(s: ThreadSummary) -> Self {
        ThreadSummaryDto {
            root_event_id: s.root_event_id,
            reply_count: s.reply_count,
            latest_reply_event_id: s.latest_reply_event_id,
            latest_reply_ts: s.latest_reply_ts,
        }
    }
}

/// One namespace of per-device client state (M12, ADR 0048), as the merged
/// last-write-wins view across *all* the account's devices: per key, the newest
/// write wins and deleted keys are absent. This is what
/// `GET /v1/devices/{device_id}/state/{namespace}` returns, so a starting
/// client sees the state its sibling devices left. With `since`, it is instead
/// only the keys written since an earlier read (ADR 0131).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceStateDto {
    /// The namespace read, e.g. `drafts`.
    pub namespace: String,
    /// The merged entries, keyed by the client-chosen key (e.g. a room id).
    /// When `full` is `false`, only the keys written since the `since` cursor,
    /// with a deleted key's `value` as `null`.
    pub entries: BTreeMap<String, DeviceStateEntryDto>,
    /// `true`: `entries` is the whole namespace, deleted keys absent; replace
    /// what you hold. `false`: `entries` is a delta since the `since` cursor;
    /// merge it into what you hold. A read without `since` is always full, and
    /// one with `since` may still be.
    pub full: bool,
    /// Opaque cursor for this read. Pass it as `since` on the next read of
    /// this namespace for the account to get only what changed.
    pub cursor: String,
}

/// One winning entry in a merged device-state read (M12).
#[derive(Debug, Serialize, ToSchema)]
pub struct DeviceStateEntryDto {
    /// The opaque value the winning device wrote. Axon never interprets it.
    /// `null` only in a delta (`full: false`), where it means the key was
    /// deleted.
    pub value: Value,
    /// The device that wrote the winning value.
    pub device_id: Uuid,
    /// When the winning value was written (server clock), RFC 3339.
    pub updated_at: String,
}

impl From<DeviceStateRow> for DeviceStateEntryDto {
    fn from(row: DeviceStateRow) -> Self {
        DeviceStateEntryDto {
            // A full read drops tombstone winners; a delta keeps them, and
            // they go out as `null`, which a PUT already reserves for delete.
            value: row.value.unwrap_or(Value::Null),
            device_id: row.device_id,
            updated_at: row.updated_at.to_rfc3339(),
        }
    }
}

/// Body of `PUT /v1/devices/{device_id}/state/{namespace}` (M12): a merge-upsert.
/// Only the keys present are touched — other keys in the namespace are left
/// alone — and a `null` value deletes the key (stored as a tombstone so the
/// deletion wins the cross-device merge).
#[derive(Debug, Deserialize, ToSchema)]
pub struct PutDeviceStateRequest {
    /// The entries to write, keyed by the client-chosen key. `null` deletes.
    pub entries: BTreeMap<String, Option<Value>>,
}

/// Response of `PUT /v1/devices/{device_id}/state/{namespace}` (M12).
#[derive(Debug, Serialize, ToSchema)]
pub struct PutDeviceStateResponse {
    /// When the write landed (server clock), RFC 3339 — the last-write-wins
    /// ordering all devices share.
    pub updated_at: String,
}

/// One instance preference (`GET /v1/preferences/{key}`, ADRs 0103 and 0104).
#[derive(Debug, Serialize, ToSchema)]
pub struct PreferenceDto {
    /// Allowlisted key, such as `space_order` or `message_gestures`.
    pub key: String,
    /// The stored JSON value.
    pub value: Value,
    /// When the value was last written (server clock), RFC 3339.
    pub updated_at: String,
}

/// Body of `PUT /v1/preferences/{key}` (ADRs 0103 and 0104). `device_id` is
/// echoed on the `preferences.changed` frame so the originator can drop it.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PutPreferenceRequest {
    /// The writing device (client-supplied UUID).
    pub device_id: Uuid,
    /// The whole preference value. Last-write-wins.
    pub value: Value,
}

/// Response of `PUT /v1/preferences/{key}` (ADRs 0103 and 0104).
#[derive(Debug, Serialize, ToSchema)]
pub struct PutPreferenceResponse {
    /// When the write landed (server clock), RFC 3339.
    pub updated_at: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn redacted_row() -> TimelineRow {
        TimelineRow {
            room_key_withheld: None,
            id: 10,
            arrival_order: 10,
            event_id: "$gone:localhost".into(),
            room_id: "!room:localhost".into(),
            sender: "@alice:localhost".into(),
            state_key: None,
            prev_content: None,
            origin_ts: 1_700_000_000_000,
            event_type: "m.room.message".into(),
            content: None,
            decrypted_body_text: None,
            relates_to: None,
            redacts: None,
            redaction_event_id: Some("$redaction:localhost".into()),
            redaction_arrival_order: Some(42),
            sender_trust: None,
            utd_reason: None,
            edited: false,
            edit_count: 0,
            latest_edit_ts: None,
            reactions: None,
            poll: None,
        }
    }

    /// A timeline row carries its folded redaction's arrival order onto the
    /// wire next to the redaction id (#1273).
    #[test]
    fn a_redacted_row_reports_its_redactions_arrival_order() {
        let dto = EventDto::from_row(Uuid::nil(), redacted_row());
        assert!(dto.redacted);
        assert_eq!(
            dto.redaction_event_id.as_deref(),
            Some("$redaction:localhost")
        );
        assert_eq!(dto.redaction_arrival_order, Some(42));
        let wire = serde_json::to_value(&dto).unwrap();
        assert_eq!(wire["redaction_arrival_order"], 42);

        let plain = EventDto::from_row(
            Uuid::nil(),
            TimelineRow {
                redaction_event_id: None,
                redaction_arrival_order: None,
                ..redacted_row()
            },
        );
        assert_eq!(
            serde_json::to_value(&plain).unwrap()["redaction_arrival_order"],
            Value::Null
        );
    }

    /// A live `/v1/ws` frame is never already redacted, so it reports no
    /// redaction position.
    #[test]
    fn a_live_frame_reports_no_redaction_arrival_order() {
        let dto = EventDto::from(axon_core::LiveEvent {
            account_id: Uuid::nil(),
            event_id: "$live:localhost".into(),
            room_id: "!room:localhost".into(),
            sender: "@alice:localhost".into(),
            state_key: None,
            prev_content: None,
            origin_ts: 1_700_000_000_000,
            arrival_order: 11,
            event_type: "m.room.message".into(),
            content: Some(json!({"body": "hi"})),
            body: Some("hi".into()),
            relates_to: None,
            sender_trust: None,
            utd_reason: None,
            notifies: false,
        });
        assert_eq!(dto.redaction_event_id, None);
        assert_eq!(dto.redaction_arrival_order, None);
        assert_eq!(
            serde_json::to_value(&dto).unwrap()["redaction_arrival_order"],
            Value::Null
        );
    }

    fn edit_error(entry: serde_json::Value) -> String {
        serde_json::from_value::<EditRequest>(
            json!({"body": "https://a.example/", "url_previews": [entry]}),
        )
        .expect_err("a malformed entry is refused")
        .to_string()
    }

    /// A malformed edit preview entry names its problem, by the shape its
    /// `keep` key selects, instead of serde's generic untagged-enum message.
    #[test]
    fn a_malformed_edit_preview_entry_names_its_problem() {
        let extra =
            edit_error(json!({"matched_url": "https://a.example/", "keep": true, "title": "t"}));
        assert!(extra.contains("unknown field `title`"), "{extra}");
        let wrong_type = edit_error(json!({"matched_url": "https://a.example/", "keep": "yes"}));
        assert!(wrong_type.contains("invalid type"), "{wrong_type}");
        let new = edit_error(json!({"matched_url": "https://a.example/", "image": "x"}));
        assert!(new.contains("unknown field `image`"), "{new}");

        let parsed: EditRequest = serde_json::from_value(json!({
            "body": "https://a.example/ https://b.example/",
            "url_previews": [
                {"matched_url": "https://a.example/", "keep": true},
                {"matched_url": "https://b.example/", "title": "B"}
            ]
        }))
        .unwrap();
        assert!(matches!(
            parsed.url_previews.as_deref(),
            Some([EditPreviewRequest::Keep(_), EditPreviewRequest::New(_)])
        ));
    }
}
