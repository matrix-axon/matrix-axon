//! Matrix event rows: one per event, scoped by `account_id`.
//!
//! `axon-store` owns all event persistence. Other crates (notably `axon-sync`)
//! call [`Store::upsert_event`] with a [`NewEvent`] describing the incoming
//! Matrix timeline event. The operation is idempotent: re-delivering the same
//! `(account_id, event_id)` is a no-op, so callers need not deduplicate.

use std::collections::HashMap;
use std::sync::LazyLock;

use axon_core::poll;
use serde_json::Value;
use sqlx_core::row::Row;
use sqlx_postgres::{PgConnection, PgRow, Postgres};
use uuid::Uuid;

use crate::polls::Poll;
use crate::rooms::ROOM_SUMMARY_TOUCH_TAIL;
use crate::{Store, StoreError};

/// What [`Store::upsert_event_outcome`] did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpsertedEvent {
    /// The row's key.
    pub id: i64,
    /// Where the event sits in arrival order (ADR 0089): the row's `id`, unless
    /// backfill stored it, which places it before a newer event (#1612).
    pub arrival_order: i64,
    /// Whether this call inserted the row. `false` when it was already stored,
    /// including when this call only repaired its inline-media projection.
    pub created: bool,
}

/// SQL for the arrival position of an event older than the row `alias`: just
/// below a row placed by its own `id`, and level with one that backfill already
/// placed, so a walk of any length stays above what precedes it. Never
/// negative, which clients rely on: they use -1 for "no position".
fn position_before_sql(alias: &str) -> String {
    format!("COALESCE({alias}.arrival_order, {alias}.id - 1)")
}

/// How many of a room's newest events [`Store::newest_arrival`] considers.
const NEWEST_ARRIVAL_WINDOW: i64 = 200;

/// Result of ingesting a timeline event and any crypto provenance.
pub enum TimelineWriteOutcome {
    /// A committed projection and the immutable trust verdict to publish.
    Stored(UpsertedEvent, Option<String>),
    /// Decrypt this original envelope again before recovering a pending row.
    Pending(PendingUtd),
    /// The event ID is already associated with different data.
    Mismatch,
}

/// Data required to insert a single Matrix event into the store.
pub struct NewEvent<'a> {
    /// Matrix event ID (e.g. `$abc123:example.org`).
    pub event_id: &'a str,
    /// Matrix room ID.
    pub room_id: &'a str,
    /// Axon account this event belongs to.
    pub account_id: Uuid,
    /// Matrix user ID of the event sender.
    pub sender: &'a str,
    /// `origin_server_ts` in milliseconds since the Unix epoch.
    pub origin_ts: i64,
    /// Matrix event type string (e.g. `m.room.message`).
    pub event_type: &'a str,
    /// Decrypted event `content` as JSON. `None` for events that could not be
    /// decrypted (UTDs); back-filled by the re-decryption queue once keys arrive.
    pub content: Option<Value>,
    /// The full event envelope as dispatched to the SDK handler: type, sender,
    /// `content`, unsigned, etc. Plaintext for events the SDK decrypted; the
    /// `m.room.encrypted` envelope (ciphertext + `session_id`) for UTDs. This is
    /// the whole event, not just the ciphertext — `content` above is the
    /// extracted, decrypted payload.
    pub raw_event: Value,
    /// For a UTD (`m.room.encrypted` with `content = NULL`), the megolm
    /// `session_id` the message was encrypted with, lifted out of the envelope
    /// so the re-decryption queue can match arriving room keys to pending rows.
    /// `None` for events that arrived already decrypted. See ADR 0014.
    pub megolm_session_id: Option<&'a str>,
    /// For an `m.room.redaction` event, the `event_id` it redacts. `None` for
    /// every other event. Drives timeline-read masking of the target row.
    pub redacts: Option<&'a str>,
    /// The event's `m.relates_to` object (rel_type + event_id), captured
    /// generically (replies, edits, annotations, `m.thread`). `None` if absent.
    pub relates_to: Option<Value>,
    /// Plaintext `content.body` of a message event, lifted for fast timeline
    /// render and search ingestion. `None` for events with no textual body.
    pub decrypted_body_text: Option<&'a str>,
}

/// The original `m.room.encrypted` envelope of an event, preserved in its own
/// table independently of `events.raw_event`. Written only on the UTD path —
/// the SDK surfaces ciphertext to us only for events it could not decrypt
/// (ADR 0015).
pub struct EventCiphertext<'a> {
    /// Axon account this event belongs to.
    pub account_id: Uuid,
    /// Matrix event ID.
    pub event_id: &'a str,
    /// Matrix room ID.
    pub room_id: &'a str,
    /// Encryption algorithm, e.g. `m.megolm.v1.aes-sha2`.
    pub algorithm: &'a str,
    /// The curve25519 `sender_key` on the envelope, if present.
    pub sender_key: Option<&'a str>,
    /// The megolm `session_id`, if present.
    pub session_id: Option<&'a str>,
    /// The full `m.room.encrypted` `content` object.
    pub ciphertext: Value,
}

/// Cryptographic provenance of a successfully-decrypted event, derived from the
/// SDK's `EncryptionInfo`. Written for every decrypted event — on the live
/// dispatch path and again on re-decryption — into the megolm-session and
/// sender-device-key sibling tables (ADR 0015).
pub struct EventCrypto<'a> {
    /// Axon account this event belongs to.
    pub account_id: Uuid,
    /// Matrix event ID.
    pub event_id: &'a str,
    /// Megolm session id that decrypted the event.
    pub session_id: Option<&'a str>,
    /// Curve25519 key of the device that created the megolm session — also the
    /// sending device's identity curve25519 key.
    pub curve25519_key: Option<&'a str>,
    /// Claimed ed25519 signing key of the sending device.
    pub ed25519_key: Option<&'a str>,
    /// Whether the key reached us via forwarding rather than direct sharing.
    pub forwarded: bool,
    /// Forwarder user id, if the key was forwarded.
    pub forwarder_user_id: Option<&'a str>,
    /// Forwarder device id, if the key was forwarded.
    pub forwarder_device_id: Option<&'a str>,
    /// The sending device's id, if known.
    pub device_id: Option<&'a str>,
    /// Verification state of the sending device at decrypt time: `verified` or
    /// `unverified`. A snapshot — it can change later as devices are verified.
    pub verification_state: &'a str,
    /// The sender-trust verdict at decrypt time (M7c): `verified`,
    /// `unverified`, `unknown`, `verification_violation`, or
    /// `mismatched_sender`. `None` when no verdict could be derived. A
    /// snapshot — distinct from the sender's *current* trust, which the
    /// verification bundle reads live.
    pub sender_trust: Option<&'a str>,
}

/// Authenticated content and its derived timeline projections.
pub struct Decryption<'a> {
    pub content: &'a Value,
    pub event_type: &'a str,
    pub decrypted_body_text: Option<&'a str>,
    pub relates_to: Option<&'a Value>,
}

/// A persisted event still awaiting decryption (a UTD): `content IS NULL`, with
/// its `m.room.encrypted` ciphertext preserved in `raw_event`. The re-decryption
/// queue loads these, decrypts them once the megolm key arrives, and back-fills
/// `content` + `event_type` via [`Store::recover_decrypted_event`].
#[derive(Debug, Clone)]
pub struct PendingUtd {
    /// Stable row identity across purge and re-insertion of a Matrix event ID.
    pub id: i64,
    /// Matrix event ID — the key for the back-fill update.
    pub event_id: String,
    /// Matrix room ID the event belongs to (needed to get the `Room` handle).
    pub room_id: String,
    /// The full `m.room.encrypted` envelope as dispatched, including the
    /// ciphertext the SDK re-decrypts against.
    pub raw_event: Value,
    /// The SDK already had a room key but refused to use it for this sender.
    pub trust_refused: bool,
}

/// One row's reason for [`Store::record_utd_reasons`].
#[derive(Debug, Clone, Copy)]
pub struct UtdReasonUpdate<'a> {
    /// Only update the generation selected by the decrypt attempt.
    pub id: i64,
    /// The room the row belongs to; matched as well as the event id, like the
    /// back-fill does.
    pub room_id: &'a str,
    /// The undecryptable event.
    pub event_id: &'a str,
    /// Why it could not be decrypted.
    pub reason: &'a axon_core::UtdReason,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for PendingUtd {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(PendingUtd {
            id: row.try_get("id")?,
            event_id: row.try_get("event_id")?,
            room_id: row.try_get("room_id")?,
            raw_event: row.try_get("raw_event")?,
            trust_refused: row.try_get("trust_refused")?,
        })
    }
}

/// Columns selected for a [`PendingUtd`].
pub(crate) const PENDING_UTD_COLUMNS: &str =
    "id, event_id, room_id, raw_event, COALESCE(utd_reason = 'sender_not_trusted', false) AS trust_refused";

pub(crate) const TRUST_REFUSED_BATCH_SIZE: i64 = 128;
const BRIDGE_ANNOUNCEMENT_WINDOW_MS: i64 = 5 * 60 * 1_000;

/// A position in a room timeline — the `(origin_ts, id)` sort key of a row —
/// used for stable reverse-chronological pagination. Pass it as the `before`
/// argument to [`Store::room_timeline`] to fetch the page of older events. `id`
/// (a monotonic `BIGSERIAL`) breaks ties between events sharing an `origin_ts`,
/// so pages never overlap or skip.
///
/// This is **not** an opaque token: its fields are public so the store and its
/// callers can construct one directly. The HTTP layer (`axon-api`) serializes it
/// into an opaque cursor string, so the wire contract can stay fixed even if the
/// internal sort key changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TimelineCursor {
    /// `origin_server_ts` in milliseconds — the primary sort key.
    pub origin_ts: i64,
    /// The row's monotonic `id`, the tiebreaker within an `origin_ts`.
    pub id: i64,
}

/// Put events stamped before a bridge portal existed just after its initial
/// bridge announcements. Each of the three timestamp ranges retains its own
/// chronological order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortalHistory {
    pub created_ts: i64,
    pub bridge_ts: i64,
}

#[derive(Debug, Clone, Copy)]
pub enum RoomTimelinePosition {
    Head,
    Before(TimelineCursor),
    At(i64),
    After(TimelineCursor),
}

#[derive(Clone, Copy, Default)]
struct TimelineRange {
    after: Option<TimelineCursor>,
    before: Option<TimelineCursor>,
}

impl PortalHistory {
    /// Timestamp ranges in display order, oldest first. Actual row IDs fall
    /// strictly between MIN and MAX.
    fn ranges(self) -> [TimelineRange; 3] {
        let creation = TimelineCursor {
            origin_ts: self.created_ts,
            id: i64::MIN,
        };
        let bridge = TimelineCursor {
            origin_ts: self.bridge_ts,
            id: i64::MAX,
        };
        [
            TimelineRange {
                after: Some(creation),
                before: Some(bridge),
            },
            TimelineRange {
                after: None,
                before: Some(creation),
            },
            TimelineRange {
                after: Some(bridge),
                before: None,
            },
        ]
    }

    fn segment(self, timestamp: i64) -> usize {
        if timestamp < self.created_ts {
            1
        } else if timestamp > self.bridge_ts {
            2
        } else {
            0
        }
    }
}

/// One row of a room timeline read. Content is masked at read time for redacted
/// events: when [`redaction_event_id`](Self::redaction_event_id) is set, `content`
/// and `decrypted_body_text` are `None` even though the underlying row (and its
/// ciphertext sibling) still hold the original data.
#[derive(Debug, Clone)]
pub struct TimelineRow {
    /// The row's monotonic store id (the cursor tiebreaker).
    pub id: i64,
    /// Where the event sits in arrival order (ADR 0089): `id`, unless backfill
    /// placed it before a newer event (#1612).
    pub arrival_order: i64,
    /// Matrix event ID.
    pub event_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// Matrix user ID of the sender.
    pub sender: String,
    /// Matrix state key for state events.
    pub state_key: Option<String>,
    /// The `unsigned.prev_content` of a state event — the state content this
    /// event replaced (issue #31), e.g. the previous `m.room.member`
    /// membership/displayname. `None` for message-like events and for state
    /// events with no prior state.
    pub prev_content: Option<Value>,
    /// `origin_server_ts` in milliseconds.
    pub origin_ts: i64,
    /// Matrix event type.
    pub event_type: String,
    /// Decrypted content JSON — `None` for UTDs and for redacted events.
    pub content: Option<Value>,
    /// Plaintext body — `None` when absent or masked by redaction.
    pub decrypted_body_text: Option<String>,
    /// The event's `m.relates_to` object, if any.
    pub relates_to: Option<Value>,
    /// For a redaction event, the `event_id` it redacts.
    pub redacts: Option<String>,
    /// The `event_id` of the redaction that masked this row, if it was redacted.
    /// When several redactions match, the one that arrived last.
    pub redaction_event_id: Option<String>,
    /// The arrival order of
    /// [`redaction_event_id`](Self::redaction_event_id), so a client can name the
    /// redaction in a read receipt (#1273). The timeline strips bare redaction
    /// rows, so this is the only place a client learns where one arrived.
    pub redaction_arrival_order: Option<i64>,
    /// The sender-trust verdict snapshot from the crypto sibling (M7c), if one
    /// was recorded: `verified`, `unverified`, `unknown`, or
    /// `verification_violation`. `None` for unencrypted events and rows decrypted
    /// before the snapshot existed.
    pub sender_trust: Option<String>,
    /// Why the event could not be decrypted (ADR 0136 decision 2). `None` for
    /// an event with content, a redacted event, and a UTD with no recorded
    /// reason (one stored before reasons were kept, until its next attempt).
    pub utd_reason: Option<axon_core::UtdReason>,
    /// Positive, outbound key-sharing decision recorded for this event.
    pub room_key_withheld: Option<(i64, i64)>,
    /// Relation aggregation (M8), resolved at read time. `true` when at least one
    /// *valid* `m.replace` edit (authored by the original sender, not redacted)
    /// targets this event; the row's [`content`](Self::content) /
    /// [`decrypted_body_text`](Self::decrypted_body_text) are the latest edit's
    /// replacement rather than the original. Always `false` for a redacted row
    /// (redaction masks the edit too) and for reads that don't aggregate.
    pub edited: bool,
    /// Number of valid edits targeting this event (M8). `0` when unedited.
    pub edit_count: i64,
    /// `origin_server_ts` of the winning (latest) edit, in milliseconds (M8).
    /// `None` when unedited or redacted.
    pub latest_edit_ts: Option<i64>,
    /// Per-emoji reaction tally (M8) as a JSON object
    /// `{ "👍": { "count": 2, "senders": [...], "me": true }, … }`, resolved over
    /// every non-redacted `m.annotation` targeting this event regardless of the
    /// timeline window. `None` when the event has no reactions or for reads that
    /// don't aggregate.
    pub reactions: Option<Value>,
    /// The poll a start or end row describes (ADR 0155 section 3). `None` for
    /// every other row, for a poll that is redacted, missing or not decrypted,
    /// and for reads that don't fill it.
    pub poll: Option<Poll>,
}

/// Both verdicts come from the same snapshot as the displayed content.
#[derive(Debug)]
pub struct LinkedEventRow {
    /// The displayed content and the original event's sender trust. When
    /// `edited` is true, `decrypted_body_text` is the edit's `m.new_content.body`
    /// or `None` if absent. The ordinary timeline falls back to the original body.
    pub timeline: TimelineRow,
    /// The applied edit's recorded verdict. `None` if no valid edit applies,
    /// the original event is redacted, or the edit has no recorded verdict.
    pub edit_sender_trust: Option<String>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for LinkedEventRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        let mut timeline = TimelineRow::from_row(row)?;
        // A card must never fall back to the original body under the
        // applied edit's verdict, even if that edit has no body.
        if timeline.edited {
            timeline.decrypted_body_text = row.try_get("edit_body")?;
        }
        Ok(Self {
            timeline,
            edit_sender_trust: row.try_get("edit_sender_trust")?,
        })
    }
}

impl TimelineRow {
    /// The cursor pointing at this row, for fetching the next (older) page.
    pub fn cursor(&self) -> TimelineCursor {
        TimelineCursor {
            origin_ts: self.origin_ts,
            id: self.id,
        }
    }
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for TimelineRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(TimelineRow {
            id: row.try_get("id")?,
            arrival_order: row.try_get("arrival_order")?,
            event_id: row.try_get("event_id")?,
            room_id: row.try_get("room_id")?,
            sender: row.try_get("sender")?,
            state_key: row.try_get("state_key")?,
            prev_content: row.try_get("prev_content")?,
            origin_ts: row.try_get("origin_ts")?,
            event_type: row.try_get("event_type")?,
            content: row.try_get("content")?,
            decrypted_body_text: row.try_get("decrypted_body_text")?,
            relates_to: row.try_get("relates_to")?,
            redacts: row.try_get("redacts")?,
            redaction_event_id: row.try_get("redaction_event_id")?,
            redaction_arrival_order: row.try_get("redaction_arrival_order")?,
            sender_trust: row.try_get("sender_trust")?,
            utd_reason: axon_core::UtdReason::from_columns(
                row.try_get::<Option<String>, _>("utd_reason")?.as_deref(),
                row.try_get::<Option<String>, _>("utd_reason_detail")?
                    .as_deref(),
            ),
            room_key_withheld: row
                .try_get::<Option<i64>, _>("withheld_device_count")?
                .zip(row.try_get::<Option<i64>, _>("withheld_user_count")?),
            edited: row.try_get("edited")?,
            edit_count: row.try_get("edit_count")?,
            latest_edit_ts: row.try_get("latest_edit_ts")?,
            reactions: row.try_get("reactions")?,
            poll: None,
        })
    }
}
// Both reaction projections use the same validation and selection rules.
// This expression reads the reaction row aliased as `rx`; do not apply it to
// the target message's content. Labels are optional, untrusted display text.
fn reaction_shortcode_sql() -> &'static str {
    static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SQL.get_or_init(|| {
        let trim_chars: String = axon_core::image_pack::SHORTCODE_TRIM_CHARS
            .chars()
            .map(|c| format!("\\{:04X}", u32::from(c)))
            .collect();
        let candidates = ["shortcode", "com.beeper.reaction.shortcode"]
            .map(|field| {
                let trimmed = format!("btrim(rx.content->>'{field}', U&'{trim_chars}')");
                format!(
                    "CASE WHEN jsonb_typeof(rx.content->'{field}') = 'string' \
                 AND octet_length(rx.content->>'{field}') BETWEEN 1 AND 100 \
                 AND {trimmed} <> '' \
                 AND rx.content->>'{field}' COLLATE \"C\" !~ U&'[\\0001-\\001F\\007F-\\009F]' \
                 THEN {trimmed} END"
                )
            })
            .join(", ");
        format!(
            "CASE WHEN octet_length(rx.relates_to->>'key') <= 2048 \
         AND rx.relates_to->>'key' ~ '^mxc://[^/]+/[^/]+$' \
         THEN COALESCE({candidates}) END"
        )
    })
}

// At most REACTION_AGG_PAIR_CAP labels of at most 100 bytes enter this array.
// Prefer the oldest valid label in the same retained representative set used
// for counts/senders; event_id breaks timestamp ties deterministically.
const REACTION_SHORTCODE_AGG: &str = "(array_agg(capped.shortcode ORDER BY capped.origin_ts, capped.event_id) FILTER (WHERE capped.shortcode IS NOT NULL))[1]";

/// Whether the event `ev` is a valid edit of the root `e`, except that it may
/// itself be redacted. The aliases are compile-time SQL identifiers.
///
/// An edit of a poll start counts only when its replacement is a whole poll.
/// Ingestion stores text for exactly those edits (`axon_core::poll::start_text`),
/// so the check here is on the stored text. An edit of a poll end never counts,
/// since it could put any words in the end's place (ADR 0155 section 3).
pub(crate) fn is_edit_of(ev: &str, e: &str) -> String {
    let starts = sql_list(&poll::START_TYPES);
    let ends = sql_list(&poll::END_TYPES);
    format!(
        "{ev}.account_id = {e}.account_id AND {ev}.room_id = {e}.room_id \
           AND {ev}.relates_to->>'rel_type' = 'm.replace' \
           AND {ev}.relates_to->>'event_id' = {e}.event_id \
           AND {ev}.sender = {e}.sender AND {ev}.event_type = {e}.event_type \
           AND {ev}.raw_event->>'state_key' IS NULL AND {e}.raw_event->>'state_key' IS NULL \
           AND {e}.relates_to->>'rel_type' IS DISTINCT FROM 'm.replace' \
           AND jsonb_typeof({ev}.content->'m.new_content') = 'object' \
           AND ({ev}.content->'m.new_content'->>'msgtype' IS NOT DISTINCT FROM {e}.content->>'msgtype') \
           AND {ev}.event_type NOT IN ({ends}) \
           AND ({ev}.event_type NOT IN ({starts}) OR {ev}.decrypted_body_text IS NOT NULL)"
    )
}

/// Latest valid edit for root alias `e`, shared by timelines and media authorization.
/// A poll's new text is the one ingestion stored, since its content has no `body`.
pub(crate) fn latest_edit_lateral() -> String {
    let is_edit = is_edit_of("ev", "e");
    let redacted = crate::event_visibility::event_is_redacted("ev");
    let starts = sql_list(&poll::START_TYPES);
    format!(
        "LEFT JOIN LATERAL ( \
         SELECT ev.event_id AS edit_event_id, \
                ev.content->'m.new_content' AS new_content, \
                CASE WHEN ev.event_type IN ({starts}) THEN ev.decrypted_body_text \
                     ELSE ev.content->'m.new_content'->>'body' END AS new_body, \
                ev.origin_ts AS latest_edit_ts, ev.inline_media_urls, \
                COUNT(*) OVER () AS edit_count \
         FROM events ev \
         WHERE {is_edit} \
           AND NOT {redacted} \
         ORDER BY ev.origin_ts DESC, ev.id DESC LIMIT 1 \
         ) edit ON TRUE"
    )
}

/// Whether the event `e` is folded into the event it relates to, so it has no
/// timeline row, room preview or search document of its own: an edit, a
/// reaction, or a poll vote. Annotations other than `m.reaction` are not
/// aggregated (GH #112), so they keep their rows. `COALESCE(..., '')` keeps rows
/// with no `rel_type` (ordinary messages, replies).
///
/// `is_standalone_relation` in `axon-search` is the live path's copy: change
/// them together.
pub(crate) fn is_folded_relation(e: &str) -> String {
    let responses = sql_list(&poll::RESPONSE_TYPES);
    format!(
        "(COALESCE({e}.relates_to->>'rel_type', '') = 'm.replace' \
          OR (COALESCE({e}.relates_to->>'rel_type', '') = 'm.annotation' \
              AND {e}.event_type = 'm.reaction') \
          OR {e}.event_type IN ({responses}))"
    )
}

/// `types` as a SQL list of string literals. For compile-time constants only.
pub(crate) fn sql_list(types: &[&str]) -> String {
    types
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Shared SELECT projection for timeline reads, with read-time redaction masking
/// **and M8 relation aggregation** (edit collapse + reaction tally). Three
/// `LEFT JOIN LATERAL`s enrich each event `e`:
///
/// * `r` — the redaction match (`LIMIT 1` so a multiply-redacted row stays a
///   single row; a plain JOIN would duplicate it and corrupt page size). When
///   set, `content`/`decrypted_body_text` are masked to `NULL` and
///   `redaction_event_id` / `redaction_arrival_order` are the redaction's id and
///   arrival order. Ordered by arrival, newest first, so a multiply-redacted row
///   reports the redaction a read receipt must name to cover all of them (#1273).
/// * `edit` — the latest *valid* `m.replace` targeting `e`, resolved by the M8
///   rules: edit and target must be in the same room (relations are room-local);
///   edit `sender` must equal `e`'s sender (authorship, unenforced upstream per
///   ADR 0021); edit and target must share the same `event_type`; neither may be
///   a state event and the target must not itself be an `m.replace` (MSC2676);
///   the replacement `msgtype` must match the target's; and the edit must be
///   well-formed (`m.new_content` present) and not itself redacted.
///   `ORDER BY origin_ts DESC, id DESC LIMIT 1` makes the winner deterministic
///   when timestamps collide; `COUNT(*) OVER ()` carries the total valid-edit
///   count alongside the winner. The replacement body/content override the
///   original, **unless the target is redacted** — redaction wins (and zeroes
///   `edit_count` too).
/// * `react` — every non-redacted `m.reaction` (`m.annotation`) in the same room
///   targeting `e`, grouped by `key` into a `{key: {count, senders, me,
///   my_event_ids, shortcode}}` JSON object; `(sender, key)` is deduplicated via
///   `COUNT(DISTINCT sender)`, and `me` compares against the account's own
///   `user_id` (the `accounts` join `ac`). `my_event_ids` is the account user's
///   own (undeduplicated) reaction event ids for the key — the ids a client
///   redacts to withdraw the reaction, since the raw `m.reaction` rows are
///   stripped from the collapsed timeline. Reactions are first deduplicated to
///   distinct `(sender, key)` pairs (keeping each pair's lowest `event_id`), then
///   the oldest `REACTION_AGG_PAIR_CAP` pairs by `(origin_ts, event_id)` are kept
///   before grouping — so the per-key `count`/`senders`/`my_event_ids` and the
///   number of keys are all bounded *and* deterministically truncated, and one
///   sender spamming a reaction can't consume the budget and hide others
///   (`REACTION_AGG_PAIR_CAP`). Restricted to the `m.reaction` event type —
///   generic `m.annotation` aggregation is tracked separately (GH #112).
///   Optional `shortcode` uses the oldest valid label in this retained set.
///
/// Callers append their own `WHERE` (binding `account_id` as `$1`) plus ordering
/// / pagination. Selects exactly the columns [`TimelineRow`] reads. Built once via
/// [`LazyLock`] so the scan cap is interpolated from a single constant.
pub(crate) static TIMELINE_SELECT: LazyLock<String> = LazyLock::new(|| timeline_select(""));

fn timeline_select(extra_columns: &str) -> String {
    let reaction_shortcode = reaction_shortcode_sql();
    let root_redaction = crate::event_visibility::redaction_matches("rr", "e");
    let latest_edit = latest_edit_lateral();
    let reaction_redacted = crate::event_visibility::event_is_redacted("rx");
    format!(
        "SELECT e.id, COALESCE(e.arrival_order, e.id) AS arrival_order, \
            e.event_id, e.room_id, e.sender, e.raw_event->>'state_key' AS state_key, \
            e.raw_event->'unsigned'->'prev_content' AS prev_content, \
            e.origin_ts, e.event_type, \
            CASE WHEN r.event_id IS NOT NULL THEN NULL \
                 WHEN edit.new_content IS NOT NULL THEN edit.new_content \
                 ELSE e.content END AS content, \
            CASE WHEN r.event_id IS NOT NULL THEN NULL \
                 WHEN edit.new_body IS NOT NULL THEN edit.new_body \
                 ELSE e.decrypted_body_text END AS decrypted_body_text, \
            e.relates_to, e.redacts, r.event_id AS redaction_event_id, \
            r.arrival_order AS redaction_arrival_order, \
            sd.sender_trust, {extra_columns} \
            withheld.device_count AS withheld_device_count, \
            withheld.user_count AS withheld_user_count, \
            CASE WHEN r.event_id IS NULL AND e.content IS NULL THEN e.utd_reason END \
                AS utd_reason, \
            CASE WHEN r.event_id IS NULL AND e.content IS NULL THEN e.utd_reason_detail END \
                AS utd_reason_detail, \
            (r.event_id IS NULL AND edit.new_content IS NOT NULL) AS edited, \
            CASE WHEN r.event_id IS NULL THEN COALESCE(edit.edit_count, 0) ELSE 0 END \
                AS edit_count, \
            CASE WHEN r.event_id IS NULL THEN edit.latest_edit_ts END AS latest_edit_ts, \
            react.reactions AS reactions \
     FROM events e \
     JOIN accounts ac ON ac.account_id = e.account_id \
     LEFT JOIN LATERAL ( \
         SELECT rr.event_id, COALESCE(rr.arrival_order, rr.id) AS arrival_order \
         FROM events rr \
         WHERE {root_redaction} \
         ORDER BY COALESCE(rr.arrival_order, rr.id) DESC, rr.id DESC \
         LIMIT 1 \
     ) r ON TRUE \
     LEFT JOIN outgoing_room_key_withheld withheld \
         ON withheld.account_id = e.account_id AND withheld.event_id = e.event_id \
         AND withheld.room_id = e.room_id AND r.event_id IS NULL \
     {latest_edit} \
     LEFT JOIN LATERAL ( \
         SELECT jsonb_object_agg(grp.key, grp.tally) AS reactions \
         FROM ( \
             SELECT capped.key AS key, \
                    jsonb_build_object( \
                        'count', COUNT(*), \
                        'senders', jsonb_agg(capped.sender ORDER BY capped.sender), \
                        'me', bool_or(capped.is_me), \
                        'shortcode', {REACTION_SHORTCODE_AGG}, \
                        'my_event_ids', COALESCE( \
                            jsonb_agg(capped.event_id ORDER BY capped.event_id) \
                                FILTER (WHERE capped.is_me), \
                            '[]'::jsonb) \
                    ) AS tally \
             FROM ( \
                 SELECT pair.key, pair.sender, pair.event_id, pair.is_me, pair.origin_ts, pair.shortcode \
                 FROM ( \
                     SELECT DISTINCT ON (rx.sender, rx.relates_to->>'key') \
                            rx.relates_to->>'key' AS key, \
                            rx.sender               AS sender, \
                            rx.event_id             AS event_id, \
                            (rx.sender = ac.user_id) AS is_me, \
                            rx.origin_ts            AS origin_ts, \
                            {reaction_shortcode} AS shortcode \
                     FROM events rx \
                     WHERE rx.account_id = e.account_id \
                       AND rx.room_id = e.room_id \
                       AND rx.event_type = 'm.reaction' \
                       AND rx.relates_to->>'rel_type' = 'm.annotation' \
                       AND rx.relates_to->>'event_id' = e.event_id \
                       AND rx.relates_to->>'key' IS NOT NULL \
                       AND NOT {reaction_redacted} \
                     ORDER BY rx.sender, rx.relates_to->>'key', rx.event_id \
                 ) pair \
                 ORDER BY pair.origin_ts, pair.event_id \
                 LIMIT {REACTION_AGG_PAIR_CAP} \
             ) capped \
             GROUP BY capped.key \
         ) grp \
     ) react ON TRUE \
     LEFT JOIN event_sender_device_keys sd \
         ON sd.account_id = e.account_id AND sd.event_id = e.event_id"
    )
}

/// Hard cap on the number of rows any single non-paginated relation aggregation
/// read (`event_edits`, `event_reactions`, `event_replies`, `room_threads`,
/// `pinned_events`) returns. These endpoints answer in one shot rather than via a cursor, so the
/// cap bounds both the database aggregation and the response body against a
/// pathological or hostile room — a message with an absurd number of edits or a
/// room with an unbounded thread/reply count can't force an unbounded allocation.
/// Well above anything a personal account realistically produces; the paginated
/// timeline reads remain the path for genuinely large result sets.
const RELATION_READ_CAP: i64 = 1000;

/// The [`Store::room_threads`] summary query. It reads only columns
/// `events_room_thread_root_idx` covers, and filters on that index's
/// `thread_root IS NOT NULL` predicate, so the summary is an index-only scan
/// over one room's thread members (#763). `thread_root` is set by a trigger for
/// non-state `m.thread` members (migration
/// `20261019120000_room_thread_summary_index.sql`).
fn room_threads_sql() -> String {
    format!(
        "SELECT th.root_event_id, th.reply_count, \
                th.latest_reply_event_id, th.latest_reply_ts \
         FROM ( \
             SELECT thread_root               AS root_event_id, \
                    COUNT(*)                  AS reply_count, \
                    (array_agg(event_id ORDER BY origin_ts DESC, id DESC))[1] \
                        AS latest_reply_event_id, \
                    MAX(origin_ts)            AS latest_reply_ts \
             FROM events m \
             WHERE account_id = $1 AND room_id = $2 \
               AND thread_root IS NOT NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM events rr \
                   WHERE rr.account_id = m.account_id \
                     AND rr.event_type = 'm.room.redaction' \
                     AND rr.redacts = m.event_id \
               ) \
             GROUP BY thread_root \
         ) th \
         ORDER BY th.latest_reply_ts DESC, th.root_event_id \
         LIMIT {RELATION_READ_CAP}"
    )
}

/// The [`Store::thread_timeline`] query. Each kind of row is paged through its
/// own index before the page is projected: members through
/// `events_relation_target_idx`, poll ends through `events_poll_end_idx`.
fn thread_timeline_sql(before: Option<TimelineCursor>) -> String {
    let cursor = |alias: &str| match before {
        Some(_) => format!("AND ({alias}.origin_ts, {alias}.id) < ($5, $6)"),
        None => String::new(),
    };
    let (member_cursor, end_cursor) = (cursor("member"), cursor("poll_end"));
    let starts = sql_list(&poll::START_TYPES);
    let ends = sql_list(&poll::END_TYPES);
    format!(
        "{} WHERE e.id IN ( \
             (SELECT member.id FROM events member \
              WHERE member.account_id = $1 AND member.room_id = $2 \
                AND member.relates_to->>'rel_type' = 'm.thread' \
                AND member.relates_to->>'event_id' = $3 {member_cursor} \
              ORDER BY member.origin_ts DESC, member.id DESC LIMIT $4) \
             UNION ALL \
             (SELECT poll_end.id FROM events poll_end \
              JOIN events poll_start ON poll_start.account_id = poll_end.account_id \
                AND poll_start.event_id = poll_end.relates_to->>'event_id' \
                AND poll_start.room_id = poll_end.room_id \
                AND poll_start.event_type IN ({starts}) \
                AND poll_start.relates_to->>'rel_type' = 'm.thread' \
                AND poll_start.relates_to->>'event_id' = $3 \
              WHERE poll_end.account_id = $1 AND poll_end.room_id = $2 \
                AND poll_end.event_type IN ({ends}) \
                AND poll_end.relates_to->>'rel_type' = 'm.reference' {end_cursor} \
              ORDER BY poll_end.origin_ts DESC, poll_end.id DESC LIMIT $4)) \
         ORDER BY e.origin_ts DESC, e.id DESC LIMIT $4",
        TIMELINE_SELECT.as_str()
    )
}

/// Hard cap on the number of distinct `(sender, key)` reaction pairs aggregated
/// into a single event's tally — applied in the shared [`TIMELINE_SELECT`] on-row
/// reactions map and in [`Store::event_reactions`]. Unlike [`RELATION_READ_CAP`]
/// (which bounds *output rows*), this bounds what the tally aggregates over, so
/// the per-key `count`, the `senders` and `my_event_ids` arrays, and the number of
/// distinct keys are each bounded — a hostile room can't force unbounded memory or
/// response size on every timeline/get-event/reply/thread row carrying the
/// message.
///
/// The cap is applied **after** deduplicating `(sender, key)` and with a
/// deterministic order, not as a raw `LIMIT` over un-grouped reaction rows. That
/// matters for two reasons: (1) a single sender spamming the same reaction can no
/// longer consume the whole budget and hide other senders' reactions or the
/// account's own `my_event_ids` — duplicates collapse to one pair before the cap;
/// and (2) truncation is stable across identical reads (oldest pairs by
/// `(origin_ts, event_id)` win) rather than an arbitrary subset. Far above any
/// real message; a message exceeding it reports its oldest `REACTION_AGG_PAIR_CAP`
/// distinct reactions deterministically.
const REACTION_AGG_PAIR_CAP: i64 = 1000;

/// The tail of a search-outbox fan-out statement (ADR 0039). Prepended with a
/// `WITH ins AS ( <writing query> RETURNING account_id, event_id, relates_to,
/// redacts )`, it appends the index obligations for whatever the leading query
/// actually wrote: the row's own document, plus the *target* of a relation
/// (`relates_to->>'event_id'`, the top-level edit/annotation/thread target —
/// `NULL` for a plain reply, whose target nests under `m.in_reply_to` and whose
/// own document a reply never changes) and of a redaction (`redacts`). When the
/// leading query writes nothing (an idempotent no-op), `ins` is empty and no
/// obligation is appended. The exclusion of replies mirrors `events_for_index`
/// and `axon-search`'s live re-derive; the three must stay in lockstep.
const SEARCH_FANOUT_TAIL: &str = "\
    INSERT INTO search_outbox (account_id, event_id) \
    SELECT account_id, event_id FROM ins \
    UNION ALL \
    SELECT account_id, relates_to->>'event_id' FROM ins \
      WHERE relates_to->>'event_id' IS NOT NULL \
    UNION ALL \
    SELECT account_id, redacts FROM ins WHERE redacts IS NOT NULL";

impl Store {
    /// Insert a Matrix event. Idempotent: if `(account_id, event_id)` already
    /// exists its content is left unchanged. An identical re-delivery may fill
    /// a pending historical inline-media projection, atomically with normal
    /// indexing/summary notifications; later duplicates remain no-ops.
    ///
    /// Appends the search-index obligations and the room-summary touch in the
    /// **same statement** (ADR 0039, ADR 0095): the event's own document, plus
    /// the *target* of any relation (`relates_to->>'event_id'` — an edit or
    /// annotation folds into its target) or redaction (`redacts`), plus the
    /// `room_summaries` row `list_rooms` reads. Because the `INSERT … RETURNING`
    /// feeds both follow-on writes, an event change, its indexing obligation,
    /// and its activity marker commit atomically, and a no-op
    /// writes nothing — an unchanged duplicate delivery does
    /// no redundant indexing or summary work. See [`SEARCH_FANOUT_TAIL`].
    ///
    /// For an event live sync delivered: its **arrival order** is the row's `id`,
    /// the monotonic sequence in which this account ingested events. Callers hand it to clients (ADR 0089)
    /// so a read receipt can name an event in arrival order rather than in the
    /// `origin_ts` display order, which a backfilling bridge inverts. On a
    /// duplicate delivery the existing row's position is read back, so the value is
    /// stable across re-delivery.
    pub async fn upsert_event(&self, ev: &NewEvent<'_>) -> Result<i64, StoreError> {
        Ok(self.upsert_event_outcome(ev, None).await?.arrival_order)
    }

    /// [`upsert_event`](Self::upsert_event), also reporting whether this call
    /// created the row. A pager counts what it recovered from this rather than
    /// from a count taken around its writes, which would also count rows that
    /// live sync stored meanwhile (ADR 0140).
    ///
    /// `backfilled_at` is the arrival position of a backfilled event, from
    /// [`positions_before`](Self::positions_before); `None` leaves the event at
    /// its own `id`. A row already stored keeps the position it has.
    pub async fn upsert_event_outcome(
        &self,
        ev: &NewEvent<'_>,
        backfilled_at: Option<i64>,
    ) -> Result<UpsertedEvent, StoreError> {
        let mut tx = self.pool.begin().await?;
        crate::event_visibility::lock_redaction_scope(&mut tx, ev.account_id, ev.room_id).await?;
        let outcome = Self::write_event(&mut tx, ev, backfilled_at).await?;
        tx.commit().await?;
        Ok(outcome)
    }

    /// Commit decrypted content and both provenance rows together. A duplicate
    /// may carry an older trust snapshot. Never attach its keys or broadcast
    /// its plaintext against a different projection (including a pending UTD).
    pub async fn upsert_decrypted_event(
        &self,
        ev: &NewEvent<'_>,
        backfilled_at: Option<i64>,
        crypto: &EventCrypto<'_>,
    ) -> Result<TimelineWriteOutcome, StoreError> {
        if ev.account_id != crypto.account_id
            || ev.event_id != crypto.event_id
            || ev.content.is_none()
        {
            return Ok(TimelineWriteOutcome::Mismatch);
        }
        let mut tx = self.pool.begin().await?;
        crate::event_visibility::lock_redaction_scope(&mut tx, ev.account_id, ev.room_id).await?;
        let outcome = Self::write_event(&mut tx, ev, backfilled_at).await?;
        if !outcome.created {
            let matches: bool = sqlx_core::query_scalar::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM events WHERE account_id=$1 AND event_id=$2 \
                 AND room_id=$3 AND sender=$4 AND origin_ts=$5 AND event_type=$6 AND content=$7)",
            )
            .bind(ev.account_id)
            .bind(ev.event_id)
            .bind(ev.room_id)
            .bind(ev.sender)
            .bind(ev.origin_ts)
            .bind(ev.event_type)
            .bind(&ev.content)
            .fetch_one(&mut *tx)
            .await?;
            if !matches {
                // No original ciphertext accompanies a successful SDK dispatch.
                // A same-ID pending row may have a different ciphertext. Retry
                // that row through the guard after releasing the room lock.
                let sql = format!(
                    "SELECT {PENDING_UTD_COLUMNS} FROM events WHERE account_id=$1 AND event_id=$2 \
                     AND room_id=$3 AND sender=$4 AND origin_ts=$5 AND content IS NULL \
                     AND event_type='m.room.encrypted'"
                );
                let pending = sqlx_core::query_as::query_as::<Postgres, PendingUtd>(&sql)
                    .bind(ev.account_id)
                    .bind(ev.event_id)
                    .bind(ev.room_id)
                    .bind(ev.sender)
                    .bind(ev.origin_ts)
                    .fetch_optional(&mut *tx)
                    .await?;
                tx.rollback().await?;
                return Ok(pending.map_or(
                    TimelineWriteOutcome::Mismatch,
                    TimelineWriteOutcome::Pending,
                ));
            }
        }
        let trust = Self::write_event_crypto(&mut tx, crypto).await?;
        tx.commit().await?;
        Ok(TimelineWriteOutcome::Stored(outcome, trust))
    }

    /// Caller holds the room redaction lock for this transaction.
    pub(crate) async fn write_event(
        db: &mut PgConnection,
        ev: &NewEvent<'_>,
        backfilled_at: Option<i64>,
    ) -> Result<UpsertedEvent, StoreError> {
        let proofs = crate::event_visibility::capture_redaction_proofs();
        let sql = format!(
            "WITH ins AS ( \
               INSERT INTO events \
                 (event_id, room_id, account_id, sender, origin_ts, event_type, \
                  content, raw_event, megolm_session_id, redacts, relates_to, \
                  decrypted_body_text, inline_media_urls, arrival_order) \
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) \
               ON CONFLICT (account_id, event_id) DO UPDATE \
                 SET inline_media_urls = EXCLUDED.inline_media_urls \
                 WHERE events.inline_media_urls IS NULL \
                   AND events.content IS NOT DISTINCT FROM EXCLUDED.content \
                   AND events.event_type = EXCLUDED.event_type \
               RETURNING id, account_id, event_id, room_id, origin_ts, \
                         relates_to, redacts, decrypted_body_text, sender, event_type, raw_event, \
                         COALESCE(arrival_order, id) AS position, \
                         (xmax = 0) AS created \
             ), summaries AS ( {ROOM_SUMMARY_TOUCH_TAIL} ), \
             display AS ( \
               SELECT refresh_room_summary_display(account_id, room_id) \
               FROM summaries WHERE inserted \
             ), \
             outbox AS ( {SEARCH_FANOUT_TAIL} ), proofs AS ( {proofs} ) \
             SELECT ins.id, ins.position, ins.created FROM ins LEFT JOIN display ON TRUE"
        );
        // `xmax = 0` holds for a row this statement inserted, not for one its
        // `ON CONFLICT` arm repaired.
        let inserted: Option<(i64, i64, bool)> =
            sqlx_core::query_as::query_as::<Postgres, (i64, i64, bool)>(&sql)
                .bind(ev.event_id)
                .bind(ev.room_id)
                .bind(ev.account_id)
                .bind(ev.sender)
                .bind(ev.origin_ts)
                .bind(ev.event_type)
                .bind(&ev.content)
                .bind(&ev.raw_event)
                .bind(ev.megolm_session_id)
                .bind(ev.redacts)
                .bind(&ev.relates_to)
                .bind(ev.decrypted_body_text)
                .bind(crate::inline_media::inline_media_urls(
                    ev.event_type,
                    ev.content.as_ref(),
                ))
                .bind(backfilled_at)
                .fetch_optional(&mut *db)
                .await?;
        if let Some((id, arrival_order, created)) = inserted {
            return Ok(UpsertedEvent {
                id,
                arrival_order,
                created,
            });
        }
        // The insert/repair returned no row, so this event was already
        // ingested. Read its arrival order back rather than reporting none: the
        // caller's contract is "where this event sits in arrival order", and that
        // is the same answer whether this delivery created the row or not.
        let (id, arrival_order) = sqlx_core::query_as::query_as::<Postgres, (i64, i64)>(
            "SELECT id, COALESCE(arrival_order, id) FROM events \
             WHERE account_id = $1 AND event_id = $2",
        )
        .bind(ev.account_id)
        .bind(ev.event_id)
        .fetch_one(&mut *db)
        .await?;
        Ok(UpsertedEvent {
            id,
            arrival_order,
            created: false,
        })
    }

    /// For each of `event_ids` already stored, the arrival position an older
    /// event takes. A page of history runs newest first, so each event on it is
    /// placed before the ones already passed (#1612).
    pub async fn positions_before(
        &self,
        account_id: Uuid,
        event_ids: &[String],
    ) -> Result<HashMap<String, i64>, StoreError> {
        let sql = format!(
            "SELECT e.event_id, {} FROM events e \
             WHERE e.account_id = $1 AND e.event_id = ANY($2)",
            position_before_sql("e")
        );
        let rows: Vec<(String, i64)> = sqlx_core::query_as::query_as(&sql)
            .bind(account_id)
            .bind(event_ids)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().collect())
    }

    /// Move each of `inserted` below any newer event on its page that now sits
    /// under it, and return how many moved. `page` runs newest first.
    ///
    /// For a page written with no newer event known to be stored: live sync can
    /// store one of its newest events part way, and the older events written
    /// after that got higher ids (#1612). Only rows this page created may be
    /// named. Live sync has already sent clients the position of its own.
    pub async fn place_below_newer(
        &self,
        account_id: Uuid,
        page: &[String],
        inserted: &[String],
    ) -> Result<u64, StoreError> {
        let sql = format!(
            "WITH page AS ( \
                 SELECT e.id, e.event_id, p.ord, {} AS position_before \
                 FROM unnest($2::text[]) WITH ORDINALITY AS p(event_id, ord) \
                 JOIN events e ON e.account_id = $1 AND e.event_id = p.event_id \
             ), placed AS ( \
                 SELECT older.id, min(newer.position_before) AS position \
                 FROM page older JOIN page newer ON newer.ord < older.ord \
                 WHERE older.event_id = ANY($3) \
                 GROUP BY older.id \
             ) \
             UPDATE events e SET arrival_order = placed.position \
             FROM placed \
             WHERE e.id = placed.id \
               AND placed.position < COALESCE(e.arrival_order, e.id)",
            position_before_sql("e")
        );
        Ok(sqlx_core::query::query(&sql)
            .bind(account_id)
            .bind(page)
            .bind(inserted)
            .execute(&self.pool)
            .await?
            .rows_affected())
    }

    /// The arrival position before everything stored in a room. For a walk that
    /// saved its token before it saved a position. `None` when nothing is stored.
    pub async fn position_before_room(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let sql = format!(
            "SELECT min({}) FROM events e WHERE e.account_id = $1 AND e.room_id = $2",
            position_before_sql("e")
        );
        Ok(sqlx_core::query_scalar::query_scalar(&sql)
            .bind(account_id)
            .bind(room_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// The event that arrived last in a room, among its [`NEWEST_ARRIVAL_WINDOW`]
    /// newest by `origin_ts`. `None` when nothing is stored.
    ///
    /// The fallback receipt target when a room is marked read without being
    /// opened and matrix-sdk holds none of its events (ADR 0153). The window
    /// keeps the read on `events_room_timeline_idx`, since no index covers
    /// arrival order. An event that arrived last but is stamped older than the
    /// whole window is missed, and the receipt then stops short of it. Among
    /// events sharing the window's oldest timestamp, the last to arrive are kept.
    ///
    /// Backfilled events can share a position (ADR 0089, #1612), so the newest
    /// by `origin_ts` wins a tie.
    pub async fn newest_arrival(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(sqlx_core::query_scalar::query_scalar(
            "SELECT event_id FROM ( \
                 SELECT event_id, origin_ts, id, COALESCE(arrival_order, id) AS position \
                 FROM events WHERE account_id = $1 AND room_id = $2 \
                 ORDER BY origin_ts DESC, position DESC, id DESC LIMIT $3 \
             ) recent \
             ORDER BY position DESC, origin_ts DESC, id DESC LIMIT 1",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(NEWEST_ARRIVAL_WINDOW)
        .fetch_optional(&self.read_pool)
        .await?)
    }

    /// The arrival position of an event missing from a limited sync: before the
    /// earliest stored event of the batch that sync did return (ADR 0140).
    /// `None` for a lag probe, which has no batch.
    pub async fn position_before_gap_batch(&self, gap_id: i64) -> Result<Option<i64>, StoreError> {
        let sql = format!(
            "SELECT min({}) FROM room_timeline_gaps g \
             JOIN events e ON e.account_id = g.account_id \
                          AND e.event_id = ANY(g.batch_event_ids) \
             WHERE g.id = $1",
            position_before_sql("e")
        );
        Ok(sqlx_core::query_scalar::query_scalar(&sql)
            .bind(gap_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// The arrival position of every event missing from a hole that is read back
    /// to the room's marker (#1150): before the limited batch, or for a lag
    /// probe, before everything stored since the lag began. Such a walk also
    /// passes events stored before the hole, and what it finds below them still
    /// arrived after them. `None` when nothing stored places the hole.
    ///
    /// A probe's boundary is when the last event before the lag was stored, so
    /// that event is not part of the lag. Nor is one stored since with a position
    /// of its own: another walk put it among older history, and the hole must
    /// not rank down there with it.
    pub async fn position_of_bounded_gap(&self, gap_id: i64) -> Result<Option<i64>, StoreError> {
        if let Some(position) = self.position_before_gap_batch(gap_id).await? {
            return Ok(Some(position));
        }
        let sql = format!(
            "SELECT min({}) FROM room_timeline_gaps g \
             JOIN events e ON e.account_id = g.account_id AND e.room_id = g.room_id \
                          AND e.received_at > g.stored_before \
                          AND e.arrival_order IS NULL \
             WHERE g.id = $1",
            position_before_sql("e")
        );
        Ok(sqlx_core::query_scalar::query_scalar(&sql)
            .bind(gap_id)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Persist the original ciphertext envelope for a UTD. Idempotent: the
    /// ciphertext never changes, so a re-insert for the same `(account_id,
    /// event_id)` is a no-op.
    pub async fn insert_event_ciphertext(&self, c: &EventCiphertext<'_>) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "INSERT INTO event_ciphertext \
             (account_id, event_id, room_id, algorithm, sender_key, session_id, ciphertext) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (account_id, event_id) DO NOTHING",
        )
        .bind(c.account_id)
        .bind(c.event_id)
        .bind(c.room_id)
        .bind(c.algorithm)
        .bind(c.sender_key)
        .bind(c.session_id)
        .bind(&c.ciphertext)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Record the crypto provenance of a decrypted event into both sibling
    /// tables (megolm session + sender device keys). Upserts: a UTD has no
    /// provenance at persist time, so the authoritative write happens on
    /// re-decryption; a later, better state overwrites an earlier one.
    ///
    /// **Exception — `sender_trust` is write-once-non-null.** The four-valued
    /// verdict is an *immutable at-decrypt snapshot* (M7c, ADR 0031): the trust
    /// Matrix's evidence reported when the event first decrypted. A duplicate
    /// delivery or a later re-decryption after the sender's trust changed must
    /// not rewrite history, so it is `COALESCE`d — the first recorded non-null
    /// verdict wins, while a still-`NULL` value (the initial UTD never decrypted)
    /// is still populated by the re-decryption that first reads the event. The
    /// coarse legacy `verification_state` keeps its overwrite contract untouched.
    ///
    /// Returns the **effective stored `sender_trust`** after the upsert (the
    /// `COALESCE`d value), so a caller emitting a live `timeline.event` frame can
    /// advertise the *persisted* verdict rather than the freshly-derived one —
    /// the two diverge on a duplicate delivery whose trust changed, and the wire
    /// contract is that the live frame carries the same frozen snapshot as the
    /// HTTP read (ADR 0031).
    pub async fn upsert_event_crypto(
        &self,
        c: &EventCrypto<'_>,
    ) -> Result<Option<String>, StoreError> {
        let mut connection = self.pool.acquire().await?;
        Self::write_event_crypto(&mut connection, c).await
    }

    pub(crate) async fn write_event_crypto(
        connection: &mut PgConnection,
        c: &EventCrypto<'_>,
    ) -> Result<Option<String>, StoreError> {
        sqlx_core::query::query(
            "INSERT INTO event_megolm_session \
             (account_id, event_id, session_id, sender_curve25519_key, \
              sender_claimed_ed25519_key, forwarded, forwarder_user_id, forwarder_device_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (account_id, event_id) DO UPDATE SET \
               session_id = EXCLUDED.session_id, \
               sender_curve25519_key = EXCLUDED.sender_curve25519_key, \
               sender_claimed_ed25519_key = EXCLUDED.sender_claimed_ed25519_key, \
               forwarded = EXCLUDED.forwarded, \
               forwarder_user_id = EXCLUDED.forwarder_user_id, \
               forwarder_device_id = EXCLUDED.forwarder_device_id",
        )
        .bind(c.account_id)
        .bind(c.event_id)
        .bind(c.session_id)
        .bind(c.curve25519_key)
        .bind(c.ed25519_key)
        .bind(c.forwarded)
        .bind(c.forwarder_user_id)
        .bind(c.forwarder_device_id)
        .execute(&mut *connection)
        .await?;

        let stored = sqlx_core::query::query(
            "INSERT INTO event_sender_device_keys \
             (account_id, event_id, device_id, curve25519_key, ed25519_key, verification_state, sender_trust) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (account_id, event_id) DO UPDATE SET \
               device_id = EXCLUDED.device_id, \
               curve25519_key = EXCLUDED.curve25519_key, \
               ed25519_key = EXCLUDED.ed25519_key, \
               verification_state = EXCLUDED.verification_state, \
               sender_trust = COALESCE(event_sender_device_keys.sender_trust, EXCLUDED.sender_trust) \
             RETURNING sender_trust",
        )
        .bind(c.account_id)
        .bind(c.event_id)
        .bind(c.device_id)
        .bind(c.curve25519_key)
        .bind(c.ed25519_key)
        .bind(c.verification_state)
        .bind(c.sender_trust)
        .fetch_one(&mut *connection)
        .await?;
        Ok(stored.try_get("sender_trust")?)
    }

    /// Load the pending UTDs in `room_id` encrypted with `session_id` — the rows
    /// a freshly-arrived megolm room key can decrypt. Uses the partial
    /// `events_pending_utd_idx` (account, room, session WHERE content IS NULL).
    pub async fn pending_utds_for_session(
        &self,
        account_id: Uuid,
        room_id: &str,
        session_id: &str,
    ) -> Result<Vec<PendingUtd>, StoreError> {
        let sql = format!(
            "SELECT {PENDING_UTD_COLUMNS} FROM events \
             WHERE account_id = $1 AND room_id = $2 AND megolm_session_id = $3 \
               AND content IS NULL"
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, PendingUtd>(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(session_id)
            .fetch_all(&self.maintenance_pool)
            .await?;
        Ok(rows)
    }

    /// Load every pending UTD for an account, regardless of session. Used for
    /// explicit retries (`recover` and the operator API): keys may already sit
    /// in the SDK crypto store, with no fresh arrival event to trigger the
    /// session-key path.
    pub async fn pending_utds_for_account(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<PendingUtd>, StoreError> {
        let sql = format!(
            "SELECT {PENDING_UTD_COLUMNS} FROM events \
             WHERE account_id = $1 AND content IS NULL"
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, PendingUtd>(&sql)
            .bind(account_id)
            .fetch_all(&self.maintenance_pool)
            .await?;
        Ok(rows)
    }

    /// Select a bounded batch in `events.id` order of rows the SDK refused due to sender trust.
    /// With a sender, the sender index avoids scanning the rest of the account.
    pub async fn trust_refused_batch(
        &self,
        account_id: Uuid,
        sender: Option<&str>,
        after_id: i64,
    ) -> Result<Vec<PendingUtd>, StoreError> {
        let sender_filter = if sender.is_some() {
            "AND sender = $4"
        } else {
            ""
        };
        let sql = format!(
            "SELECT {PENDING_UTD_COLUMNS} FROM events \
             WHERE account_id = $1 AND id > $2 AND content IS NULL \
               AND utd_reason = 'sender_not_trusted' {sender_filter} \
             ORDER BY id LIMIT $3"
        );
        let mut query = sqlx_core::query_as::query_as::<Postgres, PendingUtd>(&sql)
            .bind(account_id)
            .bind(after_id)
            .bind(TRUST_REFUSED_BATCH_SIZE);
        if let Some(sender) = sender {
            query = query.bind(sender);
        }
        Ok(query.fetch_all(&self.maintenance_pool).await?)
    }

    /// Load pending UTDs for the startup sweep. The default excludes rows
    /// already attempted at startup. Under the relaxed policy, the durable
    /// policy-change retry owns trust refusals and may already have processed
    /// some of its backlog.
    pub async fn pending_utds_for_startup_attempt(
        &self,
        account_id: Uuid,
        include_attempted: bool,
        strict_policy: bool,
    ) -> Result<Vec<PendingUtd>, StoreError> {
        let attempt_filter = if include_attempted {
            ""
        } else {
            "AND utd_startup_redecrypt_attempted_at IS NULL"
        };
        let trust_filter = if strict_policy {
            ""
        } else {
            "AND utd_reason IS DISTINCT FROM 'sender_not_trusted'"
        };
        let sql = format!(
            "SELECT {PENDING_UTD_COLUMNS} FROM events \
             WHERE account_id = $1 AND content IS NULL {attempt_filter} {trust_filter}"
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, PendingUtd>(&sql)
            .bind(account_id)
            .fetch_all(&self.maintenance_pool)
            .await?;
        Ok(rows)
    }

    /// Mark selected rows as having had their one default startup re-decryption
    /// attempt. The `content IS NULL` guard avoids writing the marker to rows
    /// that were successfully back-filled during the sweep.
    pub async fn mark_utd_startup_redecrypt_attempted(
        &self,
        account_id: Uuid,
        row_ids: &[i64],
    ) -> Result<u64, StoreError> {
        if row_ids.is_empty() {
            return Ok(0);
        }
        let result = sqlx_core::query::query(
            "UPDATE events \
             SET utd_startup_redecrypt_attempted_at = now() \
             WHERE account_id = $1 AND id = ANY($2) AND content IS NULL \
               AND utd_startup_redecrypt_attempted_at IS NULL",
        )
        .bind(account_id)
        .bind(row_ids)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// Back-fill a successfully re-decrypted event: set its `content`, real
    /// `event_type`, and the plaintext-derived hot columns (`decrypted_body_text`,
    /// `relates_to`) that were unknown while it was a UTD. The `content IS NULL`
    /// guard keeps this idempotent and avoids clobbering a row another path
    /// already decrypted (e.g. a live dispatch that raced the queue).
    /// Returns the existing arrival order only when this call updated the row
    /// and committed. A missing or already decrypted row returns `None`.
    pub async fn update_decrypted_event(
        &self,
        account_id: Uuid,
        event_id: &str,
        content: &Value,
        event_type: &str,
        decrypted_body_text: Option<&str>,
        relates_to: Option<&Value>,
    ) -> Result<Option<i64>, StoreError> {
        // In-place decryption mints no new `events.id`, so the outbox is the only
        // durable signal that this row (and any relation/redaction target the now-
        // decrypted body reveals) needs re-indexing — appended atomically, and only
        // when the guarded UPDATE actually decrypts a still-UTD row (ADR 0039).
        // The same RETURNING feeds the room-summary touch (ADR 0095): a UTD that
        // just gained a body may become the room's activity marker even if a
        // later non-content event is already stored.
        let mut tx = self.pool.begin().await?;
        let room: Option<String> = sqlx_core::query_scalar::query_scalar(
            "SELECT room_id FROM events WHERE account_id=$1 AND event_id=$2",
        )
        .bind(account_id)
        .bind(event_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(room) = room else {
            // A missing row is a no-op. Do not let a concurrent insertion make
            // the later UPDATE write without first taking its room scope lock.
            return Ok(None);
        };
        crate::event_visibility::lock_redaction_scope(&mut tx, account_id, &room).await?;
        let arrival_order = Self::write_decryption(
            &mut tx,
            account_id,
            &room,
            event_id,
            Decryption {
                content,
                event_type,
                decrypted_body_text,
                relates_to,
            },
        )
        .await?;
        tx.commit().await?;
        Ok(arrival_order)
    }

    /// Only the writer that recovered this exact pending envelope may publish
    /// the transition. Purge and re-insertion can race the SDK decrypt.
    pub async fn recover_decrypted_event(
        &self,
        row: &PendingUtd,
        crypto: &EventCrypto<'_>,
        decryption: Decryption<'_>,
    ) -> Result<Option<i64>, StoreError> {
        if row.event_id != crypto.event_id {
            return Ok(None);
        }
        let account = crypto.account_id;
        let mut tx = self.pool.begin().await?;
        crate::event_visibility::lock_redaction_scope(&mut tx, account, &row.room_id).await?;
        let pending: Option<bool> = sqlx_core::query_scalar::query_scalar(
            "SELECT content IS NULL AND event_type='m.room.encrypted' AND raw_event=$4 \
             FROM events WHERE account_id=$1 AND room_id=$2 AND event_id=$3 AND id=$5 FOR UPDATE",
        )
        .bind(account)
        .bind(&row.room_id)
        .bind(&row.event_id)
        .bind(&row.raw_event)
        .bind(row.id)
        .fetch_optional(&mut *tx)
        .await?;
        if pending != Some(true) {
            return Ok(None);
        }
        let order =
            Self::write_decryption(&mut tx, account, &row.room_id, &row.event_id, decryption)
                .await?;
        if order.is_some() {
            Self::write_event_crypto(&mut tx, crypto).await?;
        }
        tx.commit().await?;
        Ok(order)
    }

    /// Caller holds the room redaction lock for this transaction.
    pub(crate) async fn write_decryption(
        connection: &mut PgConnection,
        account_id: Uuid,
        room: &str,
        event_id: &str,
        decryption: Decryption<'_>,
    ) -> Result<Option<i64>, StoreError> {
        let Decryption {
            content,
            event_type,
            decrypted_body_text,
            relates_to,
        } = decryption;
        let proofs = crate::event_visibility::capture_redaction_proofs();
        let sql = format!(
            "WITH ins AS ( \
               UPDATE events \
               SET content = $3, event_type = $4, decrypted_body_text = $5, relates_to = $6, inline_media_urls = $7, \
                   utd_reason = NULL, utd_reason_detail = NULL \
               WHERE account_id = $1 AND event_id = $2 AND room_id = $8 AND content IS NULL \
               RETURNING account_id, event_id, room_id, origin_ts, id, \
                         COALESCE(arrival_order, id) AS position, \
                         relates_to, redacts, decrypted_body_text, sender, event_type, raw_event \
             ), summaries AS ( {ROOM_SUMMARY_TOUCH_TAIL} ), proofs AS ( {proofs} ), \
             outbox AS ( {SEARCH_FANOUT_TAIL} ) \
             SELECT position FROM ins"
        );
        let arrival_order = sqlx_core::query_scalar::query_scalar(&sql)
            .bind(account_id)
            .bind(event_id)
            .bind(content)
            .bind(event_type)
            .bind(decrypted_body_text)
            .bind(relates_to)
            .bind(crate::inline_media::inline_media_urls(
                event_type,
                Some(content),
            ))
            .bind(room)
            .fetch_optional(connection)
            .await?;
        Ok(arrival_order)
    }

    /// Record why stored UTDs could not be decrypted (ADR 0136 decision 2), in
    /// one statement for the whole batch.
    ///
    /// Writes a row only while it is still a UTD (`content IS NULL`), so a
    /// failed attempt that races a successful back-fill cannot stamp a reason
    /// on a decrypted row, and only when its reason changed, so the routine
    /// retry of a permanently undecryptable row writes nothing. Returns the
    /// event ids whose row was updated. An event id listed twice keeps one of
    /// its reasons; callers pass each row once.
    pub async fn record_utd_reasons(
        &self,
        account_id: Uuid,
        reasons: &[UtdReasonUpdate<'_>],
    ) -> Result<Vec<String>, StoreError> {
        if reasons.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = reasons.iter().map(|u| u.id).collect();
        let room_ids: Vec<&str> = reasons.iter().map(|u| u.room_id).collect();
        let event_ids: Vec<&str> = reasons.iter().map(|u| u.event_id).collect();
        let kinds: Vec<&str> = reasons.iter().map(|u| u.reason.kind.as_str()).collect();
        let details: Vec<Option<&str>> = reasons.iter().map(|u| u.reason.detail()).collect();
        let changed = sqlx_core::query_scalar::query_scalar::<Postgres, String>(
            "UPDATE events AS e \
             SET utd_reason = v.kind, utd_reason_detail = v.detail \
             FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[], $6::bigint[]) \
                  AS v(room_id, event_id, kind, detail, id) \
             WHERE e.account_id = $1 AND e.room_id = v.room_id AND e.event_id = v.event_id AND e.id = v.id \
               AND e.content IS NULL \
               AND (e.utd_reason IS DISTINCT FROM v.kind \
                    OR e.utd_reason_detail IS DISTINCT FROM v.detail) \
             RETURNING e.event_id",
        )
        .bind(account_id)
        .bind(&room_ids)
        .bind(&event_ids)
        .bind(&kinds)
        .bind(&details)
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(changed)
    }

    /// Record what the identity-based sharing policy withheld on a successful send.
    pub async fn record_outgoing_room_key_withheld(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        (device_count, user_count): (i64, i64),
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "INSERT INTO outgoing_room_key_withheld \
                 (account_id, room_id, event_id, device_count, user_count) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (account_id, event_id) DO NOTHING",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_id)
        .bind(device_count)
        .bind(user_count)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Read an accepted send's report even if its event has yet to sync.
    pub async fn outgoing_room_key_withheld(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        Ok(sqlx_core::query_as::query_as(
            "SELECT device_count, user_count FROM outgoing_room_key_withheld \
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_id)
        .fetch_optional(&self.read_pool)
        .await?)
    }

    /// Read a room's timeline, newest first, with redaction masking.
    ///
    /// Returns up to `limit` events in `room_id` for `account_id`, ordered
    /// reverse-chronologically by `(origin_ts, id)`. Pass `before = None` for the
    /// most recent page, then the [`cursor`](TimelineRow::cursor) of the last row
    /// to fetch successively older pages. Because the cursor includes the
    /// monotonic `id`, pagination is stable: pages never overlap or skip even
    /// when several events share an `origin_ts`.
    ///
    /// A row targeted by an `m.room.redaction` comes back with `content` and
    /// `decrypted_body_text` masked to `None` and `redaction_event_id` set to the
    /// redaction's `event_id`. The masking is read-time only — the stored row and
    /// its ciphertext sibling are untouched.
    ///
    /// Relations are **collapsed** (M8): standalone `m.replace` edit events,
    /// `m.annotation` reaction events, and `m.room.redaction` events are excluded
    /// from the page — they are surfaced instead on their target row (the latest
    /// edited body in place, plus [`edited`](TimelineRow::edited) /
    /// [`edit_count`](TimelineRow::edit_count) / [`reactions`](TimelineRow::reactions)
    /// / [`redaction_event_id`](TimelineRow::redaction_event_id)), so a client gets
    /// the resolved view regardless of where the relation landed in the timeline.
    /// A redaction carries no displayable content of its own (`redacts` only), so
    /// leaving it un-collapsed renders as a blank row. Replies and thread members
    /// keep their own rows. The forensic edit/redaction events stay on disk; only
    /// the read collapses them.
    pub async fn room_timeline(
        &self,
        account_id: Uuid,
        room_id: &str,
        before: Option<TimelineCursor>,
        limit: i64,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let rows = self
            .room_timeline_range(
                account_id,
                room_id,
                TimelineRange {
                    before,
                    after: None,
                },
                false,
                limit,
            )
            .await?;
        self.with_polls(account_id, rows).await
    }

    /// Find the first announcement of each bridge-info spelling after creation.
    /// A portal needs at least one of those announcements in the setup window.
    pub async fn portal_history(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<PortalHistory>, StoreError> {
        let row: Option<(i64, i64, i64)> = sqlx_core::query_as::query_as(
            "SELECT creation.origin_ts, bridge.earliest_ts, bridge.latest_ts \
             FROM ( \
                 SELECT COALESCE( \
                     (SELECT origin_ts FROM room_state WHERE account_id = $1 AND room_id = $2 \
                      AND event_type = 'm.room.create' AND state_key = ''), \
                     (SELECT MIN(origin_ts) FROM events WHERE account_id = $1 AND room_id = $2 \
                      AND event_type = 'm.room.create' AND raw_event->>'state_key' = '') \
                 ) AS origin_ts \
             ) creation \
             CROSS JOIN LATERAL ( \
                 SELECT MIN(first.origin_ts) AS earliest_ts, MAX(first.origin_ts) AS latest_ts \
                 FROM (VALUES ('m.bridge'), ('uk.half-shot.bridge')) AS kind(event_type) \
                 CROSS JOIN LATERAL ( \
                     SELECT origin_ts FROM events \
                     WHERE account_id = $1 AND room_id = $2 AND event_type = kind.event_type \
                       AND event_type IN ('m.bridge', 'uk.half-shot.bridge') \
                       AND raw_event->>'state_key' IS NOT NULL \
                       AND origin_ts >= creation.origin_ts \
                     ORDER BY origin_ts LIMIT 1 \
                 ) first \
             ) bridge \
             WHERE creation.origin_ts IS NOT NULL AND bridge.earliest_ts IS NOT NULL",
        )
        .bind(account_id)
        .bind(room_id)
        .fetch_optional(&self.read_pool)
        .await?;
        Ok(row.and_then(|(created_ts, earliest_ts, latest_ts)| {
            let setup_end = created_ts.saturating_add(BRIDGE_ANNOUNCEMENT_WINDOW_MS);
            // Axon may have missed the original setup and only stored a
            // later metadata update. That update cannot define the boundary.
            (earliest_ts <= setup_end).then_some(PortalHistory {
                created_ts,
                bridge_ts: if latest_ts <= setup_end {
                    latest_ts
                } else {
                    earliest_ts
                },
            })
        }))
    }

    /// Resolve a forward anchor within the requested account and room.
    pub async fn room_event_position(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
    ) -> Result<Option<TimelineCursor>, StoreError> {
        let row: Option<(i64, i64)> = sqlx_core::query_as::query_as(
            "SELECT origin_ts, id FROM events WHERE account_id = $1 AND room_id = $2 AND event_id = $3",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_id)
        .fetch_optional(&self.read_pool)
        .await?;
        Ok(row.map(|(origin_ts, id)| TimelineCursor { origin_ts, id }))
    }

    /// Find the first visible event at or after the calendar timestamp, then
    /// read forward from it in display order. The anchor is part of the page.
    pub async fn room_display_timeline_from_date(
        &self,
        account_id: Uuid,
        room_id: &str,
        portal: Option<PortalHistory>,
        from_ts: i64,
        limit: i64,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let lower = TimelineCursor {
            origin_ts: from_ts,
            id: i64::MIN,
        };
        let first = self
            .room_timeline_range(
                account_id,
                room_id,
                TimelineRange {
                    after: Some(lower),
                    before: None,
                },
                true,
                1,
            )
            .await?;
        let Some(anchor) = first.first() else {
            return Ok(Vec::new());
        };
        // The page is inclusive of the anchor. Row IDs come from BIGSERIAL.
        let before_anchor = TimelineCursor {
            id: anchor.id - 1,
            ..anchor.cursor()
        };
        self.room_display_timeline(
            account_id,
            room_id,
            portal,
            RoomTimelinePosition::After(before_anchor),
            limit,
        )
        .await
    }

    /// Read the page nearest the supplied position, always newest first.
    /// A forward read walks from the anchor toward the head. A date within
    /// imported history seeks by its original date. At and beyond the end of
    /// setup, the date includes the entire imported segment.
    pub async fn room_display_timeline(
        &self,
        account_id: Uuid,
        room_id: &str,
        portal: Option<PortalHistory>,
        position: RoomTimelinePosition,
        limit: i64,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let default_ranges = [TimelineRange::default()];
        let portal_ranges = portal.map(PortalHistory::ranges);
        let ranges = portal_ranges
            .as_ref()
            .map_or(&default_ranges[..], |ranges| &ranges[..]);
        let mut ranges = ranges.to_vec();
        let segment = |timestamp| portal.map_or(0, |portal| portal.segment(timestamp));
        let last = ranges.len() - 1;
        let mut forward = false;
        let mut seeking_import = false;
        match position {
            RoomTimelinePosition::Head => {}
            RoomTimelinePosition::Before(cursor) => {
                let index = segment(cursor.origin_ts);
                ranges.truncate(index + 1);
                ranges[index].before = Some(cursor);
            }
            RoomTimelinePosition::At(timestamp) => {
                seeking_import = portal.is_some_and(|portal| timestamp < portal.created_ts);
                let index = if portal.is_some_and(|portal| timestamp >= portal.bridge_ts) {
                    last
                } else {
                    segment(timestamp)
                };
                ranges.truncate(index + 1);
                ranges[index].before = Some(TimelineCursor {
                    origin_ts: timestamp,
                    id: i64::MAX,
                });
            }
            RoomTimelinePosition::After(cursor) => {
                let index = segment(cursor.origin_ts);
                ranges.drain(..index);
                ranges[0].after = Some(cursor);
                forward = true;
            }
        }
        if !forward {
            ranges.reverse();
        }

        let mut rows = Vec::new();
        for range in ranges {
            if range
                .after
                .zip(range.before)
                .is_some_and(|(after, before)| after >= before)
            {
                continue;
            }
            let remaining = limit - rows.len() as i64;
            if remaining <= 0 {
                break;
            }
            let page = self
                .room_timeline_range(account_id, room_id, range, forward, remaining)
                .await?;
            // A date before room creation can only anchor on imported
            // history. Include setup as context once there is an anchor.
            if seeking_import && rows.is_empty() && page.is_empty() {
                break;
            }
            rows.extend(page);
        }
        if forward {
            rows.reverse();
        }
        self.with_polls(account_id, rows).await
    }

    async fn room_timeline_range(
        &self,
        account_id: Uuid,
        room_id: &str,
        range: TimelineRange,
        forward: bool,
        limit: i64,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        // The redaction match (in TIMELINE_SELECT) is a LATERAL subselect with
        // LIMIT 1 so a target event redacted more than once still yields a single
        // row (a plain JOIN would duplicate it and corrupt the page size). The
        // strip drops standalone relation events now folded into their target
        // (see `is_folded_relation`). A bare
        // `m.room.redaction` is dropped unconditionally — it has no body of its
        // own, only a `redacts` pointer, and its effect already surfaces on the
        // target row via the lateral `r` match, so an un-collapsed redaction is
        // pure blank-row noise (seen from bridges/bots that redact-and-repost
        // instead of sending `m.replace` edits).
        let folded = is_folded_relation("e");
        let mut sql =
            sqlx_core::query_builder::QueryBuilder::<Postgres>::new(TIMELINE_SELECT.as_str());
        sql.push(" WHERE e.account_id = ")
            .push_bind(account_id)
            .push(" AND e.room_id = ")
            .push_bind(room_id)
            .push(format!(
                " AND e.event_type <> 'm.room.redaction' AND NOT {folded}"
            ));
        if let Some(cursor) = range.after {
            sql.push(" AND (e.origin_ts, e.id) > (")
                .push_bind(cursor.origin_ts)
                .push(", ")
                .push_bind(cursor.id)
                .push(")");
        }
        if let Some(cursor) = range.before {
            sql.push(" AND (e.origin_ts, e.id) < (")
                .push_bind(cursor.origin_ts)
                .push(", ")
                .push_bind(cursor.id)
                .push(")");
        }
        sql.push(if forward {
            " ORDER BY e.origin_ts ASC, e.id ASC LIMIT "
        } else {
            " ORDER BY e.origin_ts DESC, e.id DESC LIMIT "
        })
        .push_bind(limit);
        Ok(sql.build_query_as().fetch_all(&self.read_pool).await?)
    }

    /// Read a single event by `(account_id, event_id)`, with the same read-time
    /// redaction masking as [`room_timeline`](Self::room_timeline): if the event
    /// has been redacted, `content` and `decrypted_body_text` come back `None`
    /// and `redaction_event_id` is set. Returns `None` when no such event exists
    /// for the account.
    pub async fn get_event(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<TimelineRow>, StoreError> {
        let row = self.get_event_without_poll(account_id, event_id).await?;
        self.with_poll(account_id, row).await
    }

    /// [`get_event`](Self::get_event) without [`TimelineRow::poll`], for callers
    /// that don't show the event. The search indexer reads a poll's start again
    /// for every vote, and counting them all each time could hold up the index.
    pub async fn get_event_without_poll(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<TimelineRow>, StoreError> {
        let sql = format!(
            "{} WHERE e.account_id = $1 AND e.event_id = $2",
            TIMELINE_SELECT.as_str()
        );
        let row = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(event_id)
            .fetch_optional(&self.read_pool)
            .await?;
        Ok(row)
    }

    /// Whether every event in `candidates` is held for this account in `room_id`
    /// and strictly precedes `anchor` in **both** arrival order and
    /// `origin_ts`. False when `anchor` or any candidate is unknown, or when
    /// `candidates` is empty.
    ///
    /// Used to tell a read receipt that is merely *stale* (it names an event
    /// older than the room's active receipt, so it cannot move the read
    /// position) from one that may be *newer* than it (issue #507). Requiring
    /// both orders to agree keeps a bridge-backfilled event — old by
    /// `origin_ts`, new by arrival — from being judged stale. Arrival is
    /// `arrival_order` where a row has one, not `id`: history that Axon pages in after a join has
    /// higher ids than the join it precedes (#1612), and comparing those kept
    /// the room's unread count at 0 for good (#1313).
    pub async fn events_precede(
        &self,
        account_id: Uuid,
        room_id: &str,
        anchor: &str,
        candidates: &[String],
    ) -> Result<bool, StoreError> {
        if candidates.is_empty() {
            return Ok(false);
        }
        let (preceding,): (i64,) = sqlx_core::query_as::query_as::<Postgres, (i64,)>(
            "SELECT count(DISTINCT p.event_id) \
             FROM events a \
             JOIN events p ON p.account_id = a.account_id AND p.room_id = a.room_id \
             WHERE a.account_id = $1 AND a.room_id = $2 AND a.event_id = $3 \
               AND p.event_id = ANY($4) AND p.origin_ts < a.origin_ts \
               AND COALESCE(p.arrival_order, p.id) < COALESCE(a.arrival_order, a.id)",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(anchor)
        .bind(candidates)
        .fetch_one(&self.pool)
        .await?;
        let distinct = candidates
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        Ok(usize::try_from(preceding).is_ok_and(|n| n == distinct))
    }

    /// Like [`get_event`](Self::get_event), but returns `None` when the local user
    /// has *left or been banned* from the event's room — the membership filter that
    /// keeps left-room content out of search results (M10, ADR 0044). Reuses the
    /// same `NOT EXISTS(m.room.member = leave/ban)` predicate as
    /// [`list_rooms`](Self::list_rooms) (ADR 0037), correlated to the account's own
    /// `user_id`. Non-destructive and reversible: re-joining a room makes its events
    /// hydrate again. A room with no definitive leave/ban row still hydrates, so
    /// missing membership data never hides a joined room's hits.
    pub async fn get_event_if_joined(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<TimelineRow>, StoreError> {
        let sql = format!(
            "{} WHERE e.account_id = $1 AND e.event_id = $2 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM room_state rs \
                     JOIN accounts ac ON ac.account_id = e.account_id \
                     WHERE rs.account_id = e.account_id AND rs.room_id = e.room_id \
                       AND rs.event_type = 'm.room.member' AND rs.state_key = ac.user_id \
                       AND rs.content->>'membership' IN ('leave', 'ban') \
               )",
            TIMELINE_SELECT.as_str()
        );
        let row = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(event_id)
            .fetch_optional(&self.read_pool)
            .await?;
        self.with_poll(account_id, row).await
    }

    /// Read the room's currently pinned events (`m.room.pinned_events`),
    /// resolved via `room_state` then joined against the timeline projection
    /// for real content — the same redaction/edit/reaction resolution as every
    /// other timeline read (issue #404, ADR 0084). Order follows the pinned
    /// list's own array order; a pinned id with no matching event (never
    /// backfilled, or a different account's room) is silently dropped rather
    /// than failing the whole read. Returns an empty list when the room has no
    /// `m.room.pinned_events` state, an empty `pinned` array, or no matching
    /// events.
    ///
    /// `content.pinned` is bounded only by the ~65KB Matrix PDU size, not by
    /// anything Axon controls, so it's truncated to [`RELATION_READ_CAP`]
    /// (keeping the pinned list's own leading order) before it drives the
    /// query — the same hostile-room guard as every other relation read in
    /// this file.
    pub async fn pinned_events(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let Some(state) = self
            .room_state(account_id, room_id, "m.room.pinned_events", "")
            .await?
        else {
            return Ok(Vec::new());
        };
        let mut pinned_ids: Vec<String> = state
            .content
            .as_ref()
            .and_then(|c| c.get("pinned"))
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if pinned_ids.is_empty() {
            return Ok(Vec::new());
        }
        pinned_ids.truncate(RELATION_READ_CAP as usize);

        let sql = format!(
            "{} WHERE e.account_id = $1 AND e.room_id = $2 AND e.event_id = ANY($3)",
            TIMELINE_SELECT.as_str()
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(&pinned_ids)
            .fetch_all(&self.read_pool)
            .await?;

        // `= ANY($3)` doesn't preserve array order, so reorder in Rust to match
        // `pinned`'s own order; an id absent from `by_id` is simply dropped.
        let mut by_id: HashMap<String, TimelineRow> =
            rows.into_iter().map(|r| (r.event_id.clone(), r)).collect();
        let pinned = pinned_ids
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect();
        self.with_polls(account_id, pinned).await
    }

    /// Read the at-decrypt sender-trust snapshot for `(account_id, event_id)` —
    /// the event's `sender` plus, if the event was decrypted, the crypto
    /// sibling's recorded device keys and trust verdicts. Returns `None` only
    /// when no such event exists for the account (a `404`); an event with no
    /// crypto sibling (unencrypted, or a UTD not yet re-decrypted) comes back
    /// with the `sender` set and the sibling fields `None`. The first production
    /// reader of `event_sender_device_keys` (M7c verification bundle).
    pub async fn event_sender_trust(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<EventSenderTrust>, StoreError> {
        let row = sqlx_core::query_as::query_as::<Postgres, EventSenderTrust>(
            "SELECT e.sender, sd.device_id, sd.curve25519_key, sd.ed25519_key, \
                    sd.verification_state, sd.sender_trust, \
                    ms.session_id, ms.forwarded, ms.forwarder_user_id, ms.forwarder_device_id \
             FROM events e \
             LEFT JOIN event_sender_device_keys sd \
                 ON sd.account_id = e.account_id AND sd.event_id = e.event_id \
             LEFT JOIN event_megolm_session ms \
                 ON ms.account_id = e.account_id AND ms.event_id = e.event_id \
             WHERE e.account_id = $1 AND e.event_id = $2",
        )
        .bind(account_id)
        .bind(event_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// Returns the `TIMELINE_SELECT` row for `event_id` as a [`LinkedEventRow`],
    /// or `None` if the account has not stored the event. The caller must
    /// check the room ID.
    ///
    /// When edited, the card uses the edit's `m.new_content.body` or `None`,
    /// with no fallback to the original body. `edit_sender_trust` is `None`
    /// for a redacted original, no valid edit, or an edit without a verdict.
    /// Reading both verdicts alongside the content prevents a concurrent
    /// edit removal from hiding a mismatch warning.
    pub async fn linked_event(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<LinkedEventRow>, StoreError> {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            let select = timeline_select(
                "edit.new_body AS edit_body, CASE WHEN r.event_id IS NULL THEN (\
                    SELECT ed.sender_trust FROM event_sender_device_keys ed \
                    WHERE ed.account_id = e.account_id AND ed.event_id = edit.edit_event_id\
                ) END AS edit_sender_trust,",
            );
            format!("{select} WHERE e.account_id = $1 AND e.event_id = $2")
        });
        let row: Option<LinkedEventRow> = sqlx_core::query_as::query_as(SQL.as_str())
            .bind(account_id)
            .bind(event_id)
            .fetch_optional(&self.read_pool)
            .await?;
        let Some(mut row) = row else {
            return Ok(None);
        };
        self.attach_polls(account_id, std::slice::from_mut(&mut row.timeline))
            .await?;
        Ok(Some(row))
    }

    /// The forensic edit history of an event (M8): every `m.replace` targeting
    /// `event_id`, oldest first, *unfiltered* by the resolution rules. Unlike the
    /// collapsed timeline (which surfaces only the latest valid edit), this is the
    /// raw trail — including edits from a non-sender or an incompatible
    /// `msgtype` — for clients that want to show or audit "edited N times". Each
    /// row's `content` is that edit event's own content (with `m.new_content`).
    /// Redacted edits come back masked like any other redacted row.
    pub async fn event_edits(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let sql = format!(
            "{} WHERE e.account_id = $1 \
               AND e.relates_to->>'rel_type' = 'm.replace' \
               AND e.relates_to->>'event_id' = $2 \
               AND e.room_id = ( \
                   SELECT t.room_id FROM events t \
                   WHERE t.account_id = $1 AND t.event_id = $2 LIMIT 1 \
               ) \
             ORDER BY e.origin_ts ASC, e.id ASC \
             LIMIT {RELATION_READ_CAP}",
            TIMELINE_SELECT.as_str()
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(event_id)
            .fetch_all(&self.read_pool)
            .await?;
        Ok(rows)
    }

    /// Per-emoji reaction tally for an event (M8): every non-redacted
    /// `m.reaction` (`m.annotation`) in the target's room, grouped by `key`.
    /// `(sender, key)` is deduplicated so a sender who reacted with the same emoji
    /// twice counts once, and `me` reports whether this account's own user
    /// reacted. Restricted to the `m.reaction` event type — generic
    /// `m.annotation` aggregation by `(event_type, key)` is tracked separately
    /// (GH issue #112). Resolves over every reaction on disk regardless of the
    /// timeline window — the fix for the dropped-reaction bug (GH issue #22).
    /// Empty when the event has no reactions.
    pub async fn event_reactions(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Vec<ReactionTally>, StoreError> {
        // Deduplicate to distinct `(sender, key)` pairs (keeping each pair's lowest
        // `event_id`), then keep the oldest `REACTION_AGG_PAIR_CAP` pairs before
        // grouping (see the constant). Bounding the deduplicated, deterministically
        // ordered pair set caps every per-key array (`senders`, `my_event_ids`),
        // the distinct-sender `count`, and the number of keys — and one sender
        // spamming a reaction can't consume the budget or hide other senders.
        let reaction_shortcode = reaction_shortcode_sql();
        let reaction_redacted = crate::event_visibility::event_is_redacted("rx");
        let sql = format!(
            "SELECT capped.key                       AS key, \
                    COUNT(*)                          AS count, \
                    array_agg(capped.sender ORDER BY capped.sender) AS senders, \
                    COALESCE( \
                        array_agg(capped.event_id ORDER BY capped.event_id) \
                            FILTER (WHERE capped.is_me), \
                        ARRAY[]::text[] \
                    ) AS my_event_ids, \
                    bool_or(capped.is_me) AS me, \
                    {REACTION_SHORTCODE_AGG} AS shortcode \
             FROM ( \
                 SELECT pair.key, pair.sender, pair.event_id, pair.is_me, pair.origin_ts, pair.shortcode \
                 FROM ( \
                     SELECT DISTINCT ON (rx.sender, rx.relates_to->>'key') \
                            rx.relates_to->>'key' AS key, \
                            rx.sender               AS sender, \
                            rx.event_id             AS event_id, \
                            (rx.sender = ac.user_id) AS is_me, \
                            rx.origin_ts            AS origin_ts, \
                            {reaction_shortcode} AS shortcode \
                     FROM events rx \
                     JOIN accounts ac ON ac.account_id = rx.account_id \
                     WHERE rx.account_id = $1 \
                       AND rx.event_type = 'm.reaction' \
                       AND rx.relates_to->>'rel_type' = 'm.annotation' \
                       AND rx.relates_to->>'event_id' = $2 \
                       AND rx.relates_to->>'key' IS NOT NULL \
                       AND rx.room_id = ( \
                           SELECT t.room_id FROM events t \
                           WHERE t.account_id = $1 AND t.event_id = $2 LIMIT 1 \
                       ) \
                       AND NOT {reaction_redacted} \
                     ORDER BY rx.sender, rx.relates_to->>'key', rx.event_id \
                 ) pair \
                 ORDER BY pair.origin_ts, pair.event_id \
                 LIMIT {REACTION_AGG_PAIR_CAP} \
             ) capped \
             GROUP BY capped.key \
             ORDER BY count DESC, key ASC"
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, ReactionTally>(&sql)
            .bind(account_id)
            .bind(event_id)
            .fetch_all(&self.read_pool)
            .await?;
        Ok(rows)
    }

    /// Direct replies to an event (M8): events whose nested
    /// `m.relates_to.m.in_reply_to.event_id` is `event_id` **and** which carry no
    /// `rel_type` — that last clause is what distinguishes a plain reply from a
    /// thread member (which also nests an `m.in_reply_to` fallback). Oldest first,
    /// redaction-masked: a redacted reply is still returned (structure preserved)
    /// but with its content masked.
    pub async fn event_replies(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let sql = format!(
            "{} WHERE e.account_id = $1 \
               AND e.relates_to->>'rel_type' IS NULL \
               AND e.relates_to->'m.in_reply_to'->>'event_id' = $2 \
               AND e.room_id = ( \
                   SELECT t.room_id FROM events t \
                   WHERE t.account_id = $1 AND t.event_id = $2 LIMIT 1 \
               ) \
             ORDER BY e.origin_ts ASC, e.id ASC \
             LIMIT {RELATION_READ_CAP}",
            TIMELINE_SELECT.as_str()
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(event_id)
            .fetch_all(&self.read_pool)
            .await?;
        self.with_polls(account_id, rows).await
    }

    /// The threads in a room (M8): one summary per distinct `m.thread` root, most
    /// recently active first. `reply_count` only counts actual messages — a state
    /// event can't legitimately carry an `m.thread` relation, but a hostile or
    /// buggy client could send one, and redacted members are excluded since their
    /// content is gone; the latest reply is likewise resolved only over that
    /// surviving set. A member whose root ID is longer than the 255 bytes the
    /// spec allows an event ID is left out, since no real event can be its root
    /// and the summary index only holds bounded roots. The root event itself is
    /// not a member — fetch it with [`get_event`](Self::get_event) or page the
    /// thread with [`thread_timeline`](Self::thread_timeline), which still
    /// surfaces redacted members (masked) for structural continuity.
    pub async fn room_threads(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Vec<ThreadSummary>, StoreError> {
        let sql = room_threads_sql();
        let rows = sqlx_core::query_as::query_as::<Postgres, ThreadSummary>(&sql)
            .bind(account_id)
            .bind(room_id)
            .fetch_all(&self.read_pool)
            .await?;
        Ok(rows)
    }

    /// A thread-scoped timeline read (M8): the `m.thread` members whose root is
    /// `root_id`, newest first, with the same `(origin_ts, id)` cursor pagination
    /// and redaction masking as [`room_timeline`](Self::room_timeline). Reactions
    /// and edits to thread members are aggregated onto their rows like any other
    /// timeline read. The thread root is not included.
    ///
    /// The end of a poll started in the thread is returned too. It relates to
    /// the poll and not to the thread, and the specification places such an
    /// event where the event it relates to is (ADR 0155 section 3). It is not a
    /// member, so [`room_threads`](Self::room_threads) does not count it.
    pub async fn thread_timeline(
        &self,
        account_id: Uuid,
        room_id: &str,
        root_id: &str,
        before: Option<TimelineCursor>,
        limit: i64,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        let sql = thread_timeline_sql(before);
        let mut q = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(root_id)
            .bind(limit);
        if let Some(cursor) = before {
            q = q.bind(cursor.origin_ts).bind(cursor.id);
        }
        let rows = q.fetch_all(&self.read_pool).await?;
        self.with_polls(account_id, rows).await
    }

    /// Find the first event for `account_id` whose media URL matches `mxc_url`.
    /// Checks primary and thumbnail URLs for both plain and encrypted media, and
    /// MSC4027 annotation keys for plain media,
    /// so the caller can recover the matching encryption descriptor when needed.
    /// Attachments take precedence over reaction keys to preserve decryption.
    /// Current room and member avatars are authorized separately via room state.
    /// Choose a recent usable reaction before the union, using the key/id index
    /// and the existing redaction index. Known left/banned rooms cannot supply
    /// reaction references; missing membership data follows get_event_if_joined.
    /// Each JSON path is a separate branch so PostgreSQL can use the matching
    /// partial expression index rather than filtering every event for an
    /// account through one multi-way `OR`. The preview candidates share one
    /// redaction filter outside their indexed UNION branches. A preview an
    /// edit added is found in the replacement's `m.new_content`, and the
    /// replacement is returned; it is refused once it or its target is
    /// redacted.
    pub async fn get_event_by_mxc_url(
        &self,
        account_id: Uuid,
        mxc_url: &str,
    ) -> Result<Option<TimelineRow>, StoreError> {
        if axon_core::media::parse_mxc(mxc_url).is_none() {
            return Ok(None);
        }
        let reaction_visible = crate::event_visibility::media_room_is_visible("reaction");
        let reaction_redacted = crate::event_visibility::event_is_redacted("reaction");
        // Previews an edit carries live in its `m.new_content` (ADR 0132
        // section 8). One branch per spelling and image key, each matching a
        // partial index on replacements; the edit is unusable once it or the
        // message it replaces is redacted.
        let edit_previews = [
            ("m.url_previews", "$3", ""),
            ("m.url_previews", "$4", ""),
            ("m.url_previews", "$5", ""),
            (
                "com.beeper.linkpreviews",
                "$3",
                "AND NOT (content -> 'm.new_content' ? 'm.url_previews')",
            ),
            (
                "com.beeper.linkpreviews",
                "$4",
                "AND NOT (content -> 'm.new_content' ? 'm.url_previews')",
            ),
            (
                "com.beeper.linkpreviews",
                "$5",
                "AND NOT (content -> 'm.new_content' ? 'm.url_previews')",
            ),
        ]
        .map(|(field, probe, alias)| {
            format!(
                "SELECT id, event_id, relates_to->>'event_id' AS target FROM events \
                 WHERE account_id = $1 AND event_type = 'm.room.message' \
                   AND relates_to->>'rel_type' = 'm.replace' \
                   AND content->'m.new_content'->'{field}' @> {probe}::jsonb {alias}"
            )
        })
        .join(" UNION ALL ");
        let sql = format!(
            "WITH attachment_events AS NOT MATERIALIZED ( \
                 SELECT id, account_id, content FROM events \
                 WHERE event_type NOT IN ('m.room.avatar', 'm.room.member') \
             ) {} \
             WHERE e.account_id = $1 \
               AND e.id = ( \
                   SELECT id FROM ( \
                       SELECT id, 1 AS priority FROM attachment_events \
                       WHERE account_id = $1 AND content->>'url' = $2 \
                       UNION ALL \
                       SELECT id, 6 AS priority FROM ( \
                           SELECT reaction.id FROM events reaction \
                           WHERE reaction.account_id = $1 \
                             AND reaction.event_type = 'm.reaction' \
                             AND reaction.content->'m.relates_to'->>'rel_type' = 'm.annotation' \
                             AND reaction.content->'m.relates_to'->>'key' = $2 \
                             AND reaction.content->'m.relates_to'->>'key' LIKE 'mxc://%' \
                             AND octet_length(reaction.content->'m.relates_to'->>'key') <= 2048 \
                             AND reaction.raw_event->>'state_key' IS NULL \
                             AND jsonb_typeof(reaction.content->'m.relates_to'->'event_id') = 'string' \
                             AND reaction.content->'m.relates_to'->>'event_id' <> '' \
                             AND {reaction_visible} AND NOT {reaction_redacted} \
                           ORDER BY reaction.id DESC LIMIT 1 \
                       ) reaction_matches \
                       UNION ALL \
                       SELECT id, 1 AS priority FROM attachment_events \
                       WHERE account_id = $1 AND content->'file'->>'url' = $2 \
                       UNION ALL \
                       SELECT id, 2 AS priority FROM attachment_events \
                       WHERE account_id = $1 AND content->'info'->>'thumbnail_url' = $2 \
                       UNION ALL \
                       SELECT id, 2 AS priority FROM attachment_events \
                       WHERE account_id = $1 \
                         AND content->'info'->'thumbnail_file'->>'url' = $2 \
                       UNION ALL \
                       SELECT preview.id, 3 AS priority FROM ( \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'m.url_previews' @> $3::jsonb \
                       UNION ALL \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'m.url_previews' @> $4::jsonb \
                       UNION ALL \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'m.url_previews' @> $5::jsonb \
                       UNION ALL \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'com.beeper.linkpreviews' @> $3::jsonb \
                         AND NOT (content ? 'm.url_previews') \
                       UNION ALL \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'com.beeper.linkpreviews' @> $4::jsonb \
                         AND NOT (content ? 'm.url_previews') \
                       UNION ALL \
                       SELECT id, event_id FROM events \
                       WHERE account_id = $1 AND event_type = 'm.room.message' \
                         AND content->'com.beeper.linkpreviews' @> $5::jsonb \
                         AND NOT (content ? 'm.url_previews') \
                       ) preview \
                       WHERE NOT EXISTS (SELECT 1 FROM events rr \
                           WHERE rr.account_id = $1 AND rr.event_type = 'm.room.redaction' \
                             AND rr.redacts = preview.event_id) \
                       UNION ALL \
                       SELECT edit.id, 3 AS priority FROM ( \
                       {edit_previews} \
                       ) edit \
                       WHERE NOT EXISTS (SELECT 1 FROM events rr \
                           WHERE rr.account_id = $1 AND rr.event_type = 'm.room.redaction' \
                             AND rr.redacts IN (edit.event_id, edit.target)) \
                   ) media_matches \
                   ORDER BY priority ASC, id ASC \
                   LIMIT 1 \
               )",
            TIMELINE_SELECT.as_str()
        );
        let row = sqlx_core::query_as::query_as::<Postgres, TimelineRow>(&sql)
            .bind(account_id)
            .bind(mxc_url)
            .bind(serde_json::json!([{"og:image": mxc_url}]))
            .bind(serde_json::json!([{"matrix:image:encrypted": {"url": mxc_url}}]))
            .bind(serde_json::json!([{"beeper:image:encryption": {"url": mxc_url}}]))
            .fetch_optional(&self.read_pool)
            .await?;
        Ok(row)
    }
}

/// One emoji's reaction tally for an event (M8), from
/// [`Store::event_reactions`].
#[derive(Debug, Clone)]
pub struct ReactionTally {
    /// Optional validated custom-image shortcode from the oldest labeled retained pair.
    pub shortcode: Option<String>,
    /// The reaction key — typically an emoji, e.g. `👍`.
    pub key: String,
    /// Number of distinct senders who reacted with this key (deduplicated).
    pub count: i64,
    /// The distinct Matrix user ids that reacted with this key.
    pub senders: Vec<String>,
    /// Whether this Axon account's own user is among the senders.
    pub me: bool,
    /// The account user's own (undeduplicated) reaction event ids for this key —
    /// the events a client redacts to withdraw the reaction. Empty when `me` is
    /// false. Carried because the raw `m.reaction` rows are stripped from the
    /// collapsed timeline, so a client can no longer recover them itself.
    pub my_event_ids: Vec<String>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for ReactionTally {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(ReactionTally {
            shortcode: row.try_get("shortcode")?,
            key: row.try_get("key")?,
            count: row.try_get("count")?,
            senders: row.try_get("senders")?,
            me: row.try_get("me")?,
            my_event_ids: row.try_get("my_event_ids")?,
        })
    }
}

/// A thread summary for a room (M8), from [`Store::room_threads`]: the thread
/// root, its reply count, and the latest reply.
#[derive(Debug, Clone)]
pub struct ThreadSummary {
    /// The `event_id` of the thread root (the event the members relate to).
    pub root_event_id: String,
    /// Number of actual-message thread members: redacted members and any
    /// (illegitimate) state-event members are excluded.
    pub reply_count: i64,
    /// The `event_id` of the most recent thread member, if any.
    pub latest_reply_event_id: Option<String>,
    /// `origin_server_ts` of the most recent member, in milliseconds.
    pub latest_reply_ts: Option<i64>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for ThreadSummary {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(ThreadSummary {
            root_event_id: row.try_get("root_event_id")?,
            reply_count: row.try_get("reply_count")?,
            latest_reply_event_id: row.try_get("latest_reply_event_id")?,
            latest_reply_ts: row.try_get("latest_reply_ts")?,
        })
    }
}

/// The at-decrypt sender-trust snapshot for one event (M7c). The sibling fields
/// are `None` when the event has no `event_sender_device_keys` row (unencrypted
/// events, or a UTD not yet re-decrypted); `verification_state.is_some()` is the
/// signal that a snapshot was recorded (the column is `NOT NULL` in the sibling).
#[derive(Debug, Clone)]
pub struct EventSenderTrust {
    /// Matrix user id of the event's sender (always present).
    pub sender: String,
    /// The sending device's id at decrypt time.
    pub device_id: Option<String>,
    /// The sending device's curve25519 identity key.
    pub curve25519_key: Option<String>,
    /// The sending device's claimed ed25519 signing key.
    pub ed25519_key: Option<String>,
    /// The coarse `verified`/`unverified` verification state at decrypt time.
    pub verification_state: Option<String>,
    /// The four-valued sender-trust verdict at decrypt time.
    pub sender_trust: Option<String>,
    /// The Megolm session id the event was encrypted with (from the sibling
    /// `event_megolm_session` row; `None` for an unencrypted event or a UTD not
    /// yet re-decrypted).
    pub session_id: Option<String>,
    /// Whether the Megolm key reached us forwarded (key-share) rather than
    /// directly from the sender's device. `None` when no session row exists.
    pub forwarded: Option<bool>,
    /// If forwarded, the user id that forwarded the key.
    pub forwarder_user_id: Option<String>,
    /// If forwarded, the device id that forwarded the key.
    pub forwarder_device_id: Option<String>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for EventSenderTrust {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(EventSenderTrust {
            sender: row.try_get("sender")?,
            device_id: row.try_get("device_id")?,
            curve25519_key: row.try_get("curve25519_key")?,
            ed25519_key: row.try_get("ed25519_key")?,
            verification_state: row.try_get("verification_state")?,
            sender_trust: row.try_get("sender_trust")?,
            session_id: row.try_get("session_id")?,
            forwarded: row.try_get("forwarded")?,
            forwarder_user_id: row.try_get("forwarder_user_id")?,
            forwarder_device_id: row.try_get("forwarder_device_id")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_shortcode_sql_uses_the_exact_rust_trim_set() {
        let sql = reaction_shortcode_sql();
        assert!(std::ptr::eq(sql, reaction_shortcode_sql()));
        let escaped = sql.split("U&'").nth(1).unwrap().split('\'').next().unwrap();
        let decoded: String = escaped
            .split('\\')
            .skip(1)
            .map(|hex| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap())
            .collect();
        assert_eq!(decoded, axon_core::image_pack::SHORTCODE_TRIM_CHARS);
    }

    /// The summary query stays an index-only scan on
    /// `events_room_thread_root_idx` (#763). Disabling sequential and bitmap
    /// scans keeps a tiny test table from planning around the index. Index
    /// scans stay enabled: `enable_indexscan = off` also disables index-only
    /// scans, so every scan type then counts as disabled and the planner falls
    /// back to raw cost, where a one-page table with an empty visibility map
    /// makes a sequential scan cheaper than any index scan. With them enabled
    /// the index-only scan is the only way to read this index without a heap
    /// fetch per row. It stops being possible if the query stops implying the
    /// index's `thread_root IS NOT NULL` predicate or reads a column the index
    /// doesn't cover, and the plan then falls back to some other scan of
    /// `events`.
    ///
    /// Checked on PostgreSQL 18; check it again on a new major version. The
    /// assertion leaves out the table alias, and only the outer `events` scan
    /// can use this partial index: the redaction subquery does not imply
    /// `thread_root IS NOT NULL`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn room_threads_uses_index_only_scan() {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let store = Store::connect(&url, 1).await.expect("connect + migrate");
        let mut tx = store.pool().begin().await.expect("begin");
        for scan in ["enable_seqscan", "enable_bitmapscan"] {
            sqlx_core::query::query(&format!("SET LOCAL {scan} = off"))
                .execute(&mut *tx)
                .await
                .expect("restrict scans");
        }
        let plan: Vec<(String,)> =
            sqlx_core::query_as::query_as(&format!("EXPLAIN {}", room_threads_sql()))
                .bind(Uuid::new_v4())
                .bind("!room:localhost")
                .fetch_all(&mut *tx)
                .await
                .expect("explain");
        let plan = plan
            .into_iter()
            .map(|(line,)| line)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            plan.contains("Index Only Scan using events_room_thread_root_idx on events"),
            "room_threads no longer matches its index:\n{plan}"
        );
    }
}
