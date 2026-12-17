//! Room summaries: the cross-account room list that backs `GET /v1/rooms`.
//!
//! Activity (the sort key) and the latest event id live in the
//! `room_summaries` table (ADR 0095), maintained incrementally as events are
//! stored. Display fields (name, topic, avatar, canonical alias, room type) are
//! still point lookups into the resolved [`room_state`](crate::state)
//! projection. A room joined by two accounts yields two summaries, one per
//! `account_id` — the natural identity here is `(account_id, room_id)`.

use std::collections::{HashMap, HashSet};

use axon_core::RoomListNotification;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx_core::from_row::FromRow;
use sqlx_core::row::Row;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::{PgRow, Postgres};
use uuid::Uuid;

use crate::{Store, StoreError};

/// One `m.tag` entry on a room (`name` is the wire form, e.g. `m.favourite`).
#[derive(Debug, Clone, PartialEq)]
pub struct RoomTag {
    /// Matrix tag name (`m.favourite`, `m.lowpriority`, `u.work`, …).
    pub name: String,
    /// Optional sort order in `[0, 1]`.
    pub order: Option<f64>,
}

/// The rooms `GET /v1/rooms` lists, joined to their unread counts.
///
/// [`Store::list_rooms`] and [`Store::unread_badge_total`] both read through
/// these two fragments, so the push badge (ADR 0129) is the sum of exactly the
/// counts the client's room list shows. A join or predicate that decides which
/// rooms are listed belongs here, not in either query. A caller may add its
/// own joins between the two fragments and its own `AND` filters after the
/// second.
const LISTED_ROOMS_FROM: &str = "\
 FROM room_summaries a \
 JOIN accounts ac ON ac.account_id = a.account_id \
 LEFT JOIN room_unread_counts ruc \
   ON ruc.account_id = a.account_id AND ruc.room_id = a.room_id ";

/// Whether the summary row `a` of account `ac` is listed, given
/// [`LISTED_ROOMS_FROM`]'s joins. A macro so [`LISTED_ROOMS_WHERE`] and the
/// delta read's `listed` column are one predicate. The account's state is
/// here rather than in the join so the delta can see an inactive account's
/// rows and report them as removed (ADR 0134).
macro_rules! listed_room_predicate {
    () => {
        "ac.state = 'active' AND NOT a.hidden_left AND NOT a.hidden_tombstoned"
    };
}

/// See [`LISTED_ROOMS_FROM`].
const LISTED_ROOMS_WHERE: &str = concat!(" WHERE ", listed_room_predicate!(), " ");

/// The least a room-list delta reaches behind its cursor (ADR 0134).
const MIN_ROOM_LIST_OVERLAP_SECS: i64 = 15 * 60;

/// How far a room-list delta reaches behind its cursor (ADR 0134): four
/// maintenance statement timeouts, with a floor of
/// [`MIN_ROOM_LIST_OVERLAP_SECS`].
///
/// A listed value's stamp is taken when its statement runs, not when its
/// transaction commits, so a write that commits after a read whose clock is
/// later than its stamp is missed by that read. The longest writer is the
/// summary rebuild on the maintenance pool: a row it inserts commits after at
/// most four more maintenance statements.
pub(crate) fn room_list_overlap_for(maintenance_statement_secs: u32) -> chrono::Duration {
    chrono::Duration::seconds(
        (4 * i64::from(maintenance_statement_secs)).max(MIN_ROOM_LIST_OVERLAP_SECS),
    )
}

/// One room-list read (ADR 0134): every listed room, or what changed since an
/// earlier read, and the cursor to pass back next time.
#[derive(Debug, Clone)]
pub struct RoomListRead {
    /// `true`: `rooms` is every listed room and `removed` is empty.
    /// `false`: `rooms` is every listed room that changed after the cursor
    /// (less the overlap), and `removed` the rooms that changed and are no
    /// longer listed.
    pub full: bool,
    /// Listed rooms, newest activity first.
    pub rooms: Vec<RoomSummary>,
    /// `(account_id, room_id)` of each room a delta saw leave the list. A row
    /// that was deleted outright (a purge, a rebuild, a deleted account) is
    /// not named here; `total` is how a caller notices it.
    pub removed: Vec<(Uuid, String)>,
    /// How many rooms the list holds at this read, in the request's scope.
    pub total: u64,
    /// The database clock taken just before the rows; the next read's cursor.
    pub as_of: DateTime<Utc>,
}

/// Incremental `room_summaries` write (ADR 0095). Prepended with a
/// `WITH ins AS ( <event write> RETURNING account_id, room_id, event_id,
/// origin_ts, id, decrypted_body_text )`, it upserts one row per inserted or
/// newly-decrypted event.
///
/// The `ON CONFLICT` predicate is the activity contract `list_rooms` used to
/// recompute from `events` on every request:
///
/// - a content-bearing incoming event (`decrypted_body_text IS NOT NULL`)
///   replaces a non-content marker unconditionally — even if it is older —
///   matching `COALESCE(content MAX, any MAX)`;
/// - two markers of the same kind compare `(origin_ts, id)` and keep the
///   newer;
/// - a non-content event never displaces a content marker.
///
/// A leading `ON CONFLICT DO NOTHING` / `content IS NULL` no-op leaves `ins`
/// empty, so this writes nothing — same atomicity story as the search-outbox
/// fan-out.
pub(crate) const ROOM_SUMMARY_TOUCH_TAIL: &str = "\
    INSERT INTO room_summaries ( \
        account_id, room_id, last_activity_ts, last_event_id, \
        last_event_row_id, last_activity_is_content \
    ) \
    SELECT account_id, room_id, origin_ts, event_id, id, \
           decrypted_body_text IS NOT NULL \
    FROM ins \
    ON CONFLICT (account_id, room_id) DO UPDATE SET \
        last_activity_ts = EXCLUDED.last_activity_ts, \
        last_event_id = EXCLUDED.last_event_id, \
        last_event_row_id = EXCLUDED.last_event_row_id, \
        last_activity_is_content = EXCLUDED.last_activity_is_content \
    WHERE (EXCLUDED.last_activity_is_content \
           AND NOT room_summaries.last_activity_is_content) \
       OR ( \
            EXCLUDED.last_activity_is_content \
                = room_summaries.last_activity_is_content \
            AND (EXCLUDED.last_activity_ts, EXCLUDED.last_event_row_id) \
                > (room_summaries.last_activity_ts, \
                   room_summaries.last_event_row_id) \
          ) \
    RETURNING account_id, room_id, (xmax = 0) AS inserted";

/// One room as it appears in the cross-account room list: identity, the four
/// common display fields resolved from current room state, and the
/// most-recent-activity sort key.
#[derive(Debug, Clone)]
pub struct RoomSummary {
    /// Axon account this room belongs to.
    pub account_id: Uuid,
    /// Matrix user ID for this Axon account.
    pub account_user_id: String,
    /// Matrix room ID.
    pub room_id: String,
    /// `m.room.name` → `content.name`, if set.
    pub name: Option<String>,
    /// `m.room.topic` → `content.topic`, if set.
    pub topic: Option<String>,
    /// `m.room.avatar` → `content.url` (an `mxc://` URI), if set. Note the state
    /// event type is `m.room.avatar`, and the field inside it is `url`.
    pub avatar_url: Option<String>,
    /// `m.room.canonical_alias` → `content.alias`, if set.
    pub canonical_alias: Option<String>,
    /// `m.room.create` → `content.type`, if set (for example `m.space`).
    pub room_type: Option<String>,
    /// The room's display name as matrix-rust-sdk calculates it (ADR 0118),
    /// or `None` until the SDK reconciler has written one.
    pub display_name: Option<String>,
    /// `origin_ts` of the room's latest content-bearing event (a non-null
    /// `decrypted_body_text` — see [`Store::list_rooms`]), in milliseconds —
    /// the sort key. Falls back to the latest event of any type when the room
    /// has no content-bearing event.
    pub last_activity_ts: i64,
    /// The `event_id` at `last_activity_ts` (latest by `(origin_ts, id)`),
    /// among the same content-bearing events.
    pub last_event_id: Option<String>,
    /// SDK-derived unread notification count (issue #313, ADR 0070) — a
    /// cached read of matrix-sdk's client-side
    /// `Room::num_unread_notifications()` counter. `0` until the sync engine's
    /// watcher has written a value for this room (see
    /// [`Store::upsert_room_unread_counts`]).
    pub notification_count: i64,
    /// SDK-derived highlight count (issue #313, ADR 0070), from matrix-sdk's
    /// `Room::num_unread_mentions()` counter.
    pub highlight_count: i64,
    /// Unread messages whether or not they notify, from matrix-sdk's
    /// `Room::num_unread_messages()` counter. A muted room's new messages
    /// count here while `notification_count` stays `0`.
    pub unread_message_count: i64,
    /// This account's `m.tag` entries on the room (ADR 0103). Empty when the
    /// account has no `m.tag` row for the room.
    pub tags: Vec<RoomTag>,
    /// Whether this room appears in the account's global `m.direct` map
    /// (ADR 0103 / ADR 0055 Tier 1).
    pub is_direct: bool,
    /// The room's notification modes (ADR 0145 § 1), from
    /// `room_notification_modes`. `None` until the sync engine has captured
    /// the room.
    pub notification: Option<RoomListNotification>,
}

impl FromRow<'_, PgRow> for RoomSummary {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(RoomSummary {
            account_id: row.try_get("account_id")?,
            account_user_id: row.try_get("account_user_id")?,
            room_id: row.try_get("room_id")?,
            name: row.try_get("name")?,
            topic: row.try_get("topic")?,
            avatar_url: row.try_get("avatar_url")?,
            canonical_alias: row.try_get("canonical_alias")?,
            room_type: row.try_get("room_type")?,
            display_name: row.try_get("display_name")?,
            last_activity_ts: row.try_get("last_activity_ts")?,
            last_event_id: row.try_get("last_event_id")?,
            notification_count: row.try_get("notification_count")?,
            highlight_count: row.try_get("highlight_count")?,
            unread_message_count: row.try_get("unread_message_count")?,
            tags: parse_room_tags(row.try_get("tag_content")?),
            // Filled in after the query from global `m.direct` (ADR 0103).
            is_direct: false,
            notification: crate::notification_modes::parse_row(
                row.try_get("notification_mode")?,
                row.try_get("effective_notification_mode")?,
            ),
        })
    }
}

/// Parse `m.tag` account-data `content` into a stable `Vec<RoomTag>`.
/// Malformed or missing content is treated as untagged — a bad row must not
/// drop the room from the list.
fn parse_room_tags(content: Option<Value>) -> Vec<RoomTag> {
    let Some(tags) = content
        .as_ref()
        .and_then(|content| content.get("tags"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    tags.iter()
        .map(|(name, info)| RoomTag {
            name: name.clone(),
            order: info.get("order").and_then(Value::as_f64),
        })
        .collect()
}

/// Room ids listed in any array of an `m.direct` content object.
///
/// The SQL function `direct_map_room_ids` reads the map the same way, to find
/// the rooms an `m.direct` write flips (ADR 0134). Change both together.
fn room_ids_in_direct_map(content: &Value) -> impl Iterator<Item = &str> {
    content
        .as_object()
        .into_iter()
        .flat_map(|map| map.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str)
}

impl Store {
    /// The expected bridge for this account and room (ADR 0147). The stored
    /// selection alone provides no evidence of device or session ownership.
    pub async fn room_bridge(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(sqlx_core::query_scalar::query_scalar(
            "SELECT bridge_user_id FROM room_bridges WHERE account_id = $1 AND room_id = $2",
        )
        .bind(account_id)
        .bind(room_id)
        .fetch_optional(&self.read_pool)
        .await?)
    }

    /// Select or replace the bridge only for a room on this account's list.
    /// Lock the source rows until the upsert completes so a concurrent purge
    /// cannot finish deleting the summary and selection ahead of a stale write.
    /// FOR SHARE on the account keeps it active through the write. KEY SHARE
    /// would let deactivation commit between the eligibility check and upsert.
    /// Returns false if the account and room are not listed together.
    pub async fn set_room_bridge(
        &self,
        account_id: Uuid,
        room_id: &str,
        bridge_user_id: &str,
    ) -> Result<bool, StoreError> {
        let sql = format!(
            "INSERT INTO room_bridges (account_id, room_id, bridge_user_id) \
             SELECT a.account_id, a.room_id, $3 \
             {LISTED_ROOMS_FROM} {LISTED_ROOMS_WHERE} \
               AND a.account_id = $1 AND a.room_id = $2 \
             FOR SHARE OF a, ac \
             ON CONFLICT (account_id, room_id) DO UPDATE \
             SET bridge_user_id = EXCLUDED.bridge_user_id"
        );
        let result = sqlx_core::query::query(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(bridge_user_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Allow revocation even after a room disappears from the room list.
    /// Returns true only when this request removed a selection.
    pub async fn clear_room_bridge(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx_core::query::query(
            "DELETE FROM room_bridges WHERE account_id = $1 AND room_id = $2",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// List rooms across accounts, most-recent-activity first. `account_id =
    /// Some(id)` narrows to one account; `None` returns every account's rooms
    /// (each tagged with its own `account_id`).
    ///
    /// One query: `room_summaries` (ADR 0095) supplies the activity timestamp,
    /// latest event id, and the list-driving display / visibility fields —
    /// one row per room, maintained incrementally by
    /// [`upsert_event`](Self::upsert_event),
    /// [`update_decrypted_event`](Self::update_decrypted_event), and
    /// [`upsert_room_state`](Self::upsert_room_state) rather than recomputed
    /// from `events` / `room_state` on every request. A single join to
    /// `room_unread_counts` (issue #313, ADR 0070) supplies the unread
    /// counts. `COALESCE(..., 0)` covers a room with no unread-counts row yet
    /// (between account creation and the sync engine's first sweep), so the
    /// fields read as `0` rather than `NULL`. A `LEFT JOIN` to `account_data`
    /// on `(account_id, room_id, 'm.tag')` supplies tags (ADR 0103); `is_direct`
    /// is applied in Rust from each account's global `m.direct` row after the
    /// SQL, so a large `m.direct` blob is not repeated on every room of that
    /// account. A `LEFT JOIN` to `room_notification_modes` supplies the
    /// notification modes (ADR 0145 § 1), absent until the first capture.
    ///
    /// The activity timestamp and latest event id each prefer content-bearing
    /// events — `decrypted_body_text IS NOT NULL`, the same "does this event
    /// have a displayable body" signal `axon-search` indexing and
    /// `room_timeline` already key off of — falling back to the newest event
    /// of any type only when a room has no content-bearing event at all. That
    /// keeps membership changes, profile/avatar/name/topic state, redactions,
    /// bare reactions, and still-undecrypted `m.room.encrypted` rows from
    /// bumping a room's position once it has real messages, while a
    /// just-joined or message-less room still appears in the list (sorted by
    /// whatever non-content event it does have) instead of vanishing. A
    /// decrypted message keeps the cleartext event type once matrix-rust-sdk
    /// decrypts it, so E2EE rooms are unaffected in the normal case. The
    /// comparison lives in [`ROOM_SUMMARY_TOUCH_TAIL`], not in this read.
    ///
    /// Rooms the local user has left or been banned from are excluded via
    /// `hidden_left`, maintained when the local user's `m.room.member` state
    /// is upserted (ADR 0037). The predicate hides only on a definitive
    /// leave/ban signal — a room with no membership row for the local user
    /// still appears (`hidden_left = false`), so missing membership data never
    /// hides a joined room.
    ///
    /// Tombstoned rooms (upgraded via `m.room.tombstone`) are excluded via
    /// `hidden_tombstoned`: the old room is superseded by its replacement and
    /// should not appear alongside the new room in the list.
    ///
    /// A delta read ([`read_room_list`](Self::read_room_list), ADR 0134) finds
    /// changed rooms by `room_summaries.list_changed_at`, which a trigger
    /// stamps when one of the summary columns selected here changes. A summary
    /// column added to this list must be added to that trigger's column list
    /// too (migration `20261110120000_room_list_changed_at`, in a new
    /// migration), or a change to it alone never reaches a delta.
    pub async fn list_rooms(
        &self,
        account_id: Option<Uuid>,
    ) -> Result<Vec<RoomSummary>, StoreError> {
        let sql = format!(
            "SELECT a.account_id, ac.user_id AS account_user_id, a.room_id, \
                    a.last_activity_ts, a.last_event_id, \
                    a.name, a.topic, a.avatar_url, a.canonical_alias, a.room_type, \
                    a.display_name, \
                    COALESCE(ruc.notification_count, 0) AS notification_count, \
                    COALESCE(ruc.highlight_count, 0) AS highlight_count, \
                    COALESCE(ruc.unread_message_count, 0) AS unread_message_count, \
                    ad_tag.content AS tag_content, \
                    rnm.mode AS notification_mode, \
                    rnm.effective_mode AS effective_notification_mode \
             {LISTED_ROOMS_FROM} \
             LEFT JOIN room_notification_modes rnm \
               ON rnm.account_id = a.account_id AND rnm.room_id = a.room_id \
             LEFT JOIN account_data ad_tag \
               ON ad_tag.account_id = a.account_id \
              AND ad_tag.room_id = a.room_id \
              AND ad_tag.event_type = 'm.tag' \
             {LISTED_ROOMS_WHERE} \
               AND ($1::uuid IS NULL OR a.account_id = $1) \
             ORDER BY a.last_activity_ts DESC, a.room_id"
        );
        let mut rows = sqlx_core::query_as::query_as::<Postgres, RoomSummary>(&sql)
            .bind(account_id)
            .fetch_all(&self.pool)
            .await?;
        self.apply_is_direct(&mut rows).await?;
        Ok(rows)
    }

    /// How far a room-list delta reaches behind its cursor (ADR 0134). Public
    /// for the store's integration tests, which backdate rows across it.
    pub fn room_list_overlap(&self) -> chrono::Duration {
        self.room_list_overlap
    }

    /// Read the room list in full, or as a delta since an earlier read's
    /// `as_of` (ADR 0134).
    ///
    /// The clock is read **before** the rows, so every change this read misses
    /// carries a stamp no older than `as_of − overlap` and is in the next
    /// delta. A `since` later than the database clock did not come from this
    /// clock, so it is answered in full rather than trusted.
    pub async fn read_room_list(
        &self,
        account_id: Option<Uuid>,
        since: Option<DateTime<Utc>>,
    ) -> Result<RoomListRead, StoreError> {
        let as_of: DateTime<Utc> = sqlx_core::query_scalar::query_scalar("SELECT now()")
            .fetch_one(&self.pool)
            .await?;
        match since {
            Some(since) if since <= as_of => {
                self.room_list_changes(account_id, since - self.room_list_overlap, as_of)
                    .await
            }
            _ => {
                let rooms = self.list_rooms(account_id).await?;
                Ok(RoomListRead {
                    full: true,
                    total: rooms.len() as u64,
                    rooms,
                    removed: Vec::new(),
                    as_of,
                })
            }
        }
    }

    /// The rooms in scope whose listed values changed after `after`, split
    /// into listed rooms and rooms no longer listed, with the listed count.
    /// A room's account entering or leaving `active` is a change to every one
    /// of its rows, through `accounts.list_changed_at`.
    ///
    /// An unlisted room is reported as removed only when its own stamp or its
    /// account's moved, since only those can take a room out of the list. An
    /// unread or tag write on a room left long ago is not news to a client.
    ///
    /// One statement, so the rows and `total` share a snapshot: the count
    /// cannot disagree with the rows it is read with. The `LEFT JOIN LATERAL`
    /// keeps the count's row when nothing changed; that row has a `NULL`
    /// `room_id`, which no real row can have, since `room_id` is part of the
    /// summary's primary key.
    async fn room_list_changes(
        &self,
        account_id: Option<Uuid>,
        after: DateTime<Utc>,
        as_of: DateTime<Utc>,
    ) -> Result<RoomListRead, StoreError> {
        let sql = format!(
            "SELECT t.total, c.* \
             FROM (SELECT count(*) AS total {LISTED_ROOMS_FROM} {LISTED_ROOMS_WHERE} \
                     AND ($1::uuid IS NULL OR a.account_id = $1)) t \
             LEFT JOIN LATERAL ( \
                 SELECT a.account_id, ac.user_id AS account_user_id, a.room_id, \
                        a.last_activity_ts, a.last_event_id, \
                        a.name, a.topic, a.avatar_url, a.canonical_alias, a.room_type, \
                        a.display_name, \
                        COALESCE(ruc.notification_count, 0) AS notification_count, \
                        COALESCE(ruc.highlight_count, 0) AS highlight_count, \
                        COALESCE(ruc.unread_message_count, 0) AS unread_message_count, \
                        ad_tag.content AS tag_content, \
                        rnm.mode AS notification_mode, \
                        rnm.effective_mode AS effective_notification_mode, \
                        ({listed}) AS listed \
                 {LISTED_ROOMS_FROM} \
                 LEFT JOIN room_notification_modes rnm \
                   ON rnm.account_id = a.account_id AND rnm.room_id = a.room_id \
                 LEFT JOIN account_data ad_tag \
                   ON ad_tag.account_id = a.account_id \
                  AND ad_tag.room_id = a.room_id \
                  AND ad_tag.event_type = 'm.tag' \
                 WHERE ($1::uuid IS NULL OR a.account_id = $1) \
                   AND CASE WHEN {listed} \
                       THEN GREATEST(a.list_changed_at, ac.list_changed_at, \
                                     ruc.updated_at, ad_tag.updated_at, \
                                     rnm.updated_at) \
                       ELSE GREATEST(a.list_changed_at, ac.list_changed_at) END > $2 \
             ) c ON true \
             ORDER BY c.last_activity_ts DESC, c.room_id",
            listed = listed_room_predicate!(),
        );
        let rows = sqlx_core::query::query::<Postgres>(&sql)
            .bind(account_id)
            .bind(after)
            .fetch_all(&self.pool)
            .await?;
        let mut total = 0_i64;
        let mut rooms = Vec::new();
        let mut removed = Vec::new();
        for row in rows {
            total = row.try_get("total")?;
            let Some(room_id) = row.try_get::<Option<String>, _>("room_id")? else {
                continue;
            };
            if row.try_get::<bool, _>("listed")? {
                rooms.push(<RoomSummary as FromRow<'_, PgRow>>::from_row(&row)?);
            } else {
                removed.push((row.try_get("account_id")?, room_id));
            }
        }
        self.apply_is_direct(&mut rooms).await?;
        Ok(RoomListRead {
            full: false,
            rooms,
            removed,
            // A negative count is impossible, but must not wrap.
            total: u64::try_from(total).unwrap_or(0),
            as_of,
        })
    }

    /// The instance's unread total: the sum of `notification_count` over the
    /// rooms [`list_rooms`](Self::list_rooms) returns for every account.
    ///
    /// This is the number the web client keeps as `RoomsStore.unreadTotal`,
    /// and the number an APNs push carries as `aps.badge` (ADR 0129). Both
    /// queries read [`LISTED_ROOMS_FROM`] and [`LISTED_ROOMS_WHERE`], so a room hidden from the list can
    /// never hold the badge up.
    pub async fn unread_badge_total(&self) -> Result<u64, StoreError> {
        let sql = format!(
            "SELECT COALESCE(SUM(ruc.notification_count), 0)::bigint AS total \
             {LISTED_ROOMS_FROM} {LISTED_ROOMS_WHERE}"
        );
        let total: i64 = sqlx_core::query::query(&sql)
            .fetch_one(&self.pool)
            .await?
            .try_get("total")?;
        // A negative count is not written, but a corrupt row must not wrap.
        Ok(u64::try_from(total).unwrap_or(0))
    }

    /// Mark rooms whose id appears in any array of the account's global
    /// `m.direct` map (ADR 0103). One extra query for the distinct accounts in
    /// `rooms`, not a join, so a large `m.direct` value is not copied onto
    /// every room row.
    async fn apply_is_direct(&self, rooms: &mut [RoomSummary]) -> Result<(), StoreError> {
        if rooms.is_empty() {
            return Ok(());
        }
        let mut account_ids: Vec<Uuid> = rooms.iter().map(|room| room.account_id).collect();
        account_ids.sort_unstable();
        account_ids.dedup();
        let directs = self.direct_rooms_for_accounts(&account_ids).await?;
        for room in rooms {
            room.is_direct = directs
                .get(&room.account_id)
                .is_some_and(|ids| ids.contains(&room.room_id));
        }
        Ok(())
    }

    /// Load global `m.direct` for `account_ids` and return the room ids listed
    /// in any of that map's arrays, keyed by account.
    async fn direct_rooms_for_accounts(
        &self,
        account_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, HashSet<String>>, StoreError> {
        let rows = sqlx_core::query::query(
            "SELECT account_id, content FROM account_data \
             WHERE event_type = 'm.direct' AND room_id = $2 \
               AND account_id = ANY($1)",
        )
        .bind(account_ids)
        .bind(crate::state::GLOBAL_SCOPE)
        .fetch_all(&self.pool)
        .await?;
        let mut out: HashMap<Uuid, HashSet<String>> = HashMap::new();
        for row in rows {
            let account_id: Uuid = row.try_get("account_id")?;
            let content: Value = row.try_get("content")?;
            let ids = out.entry(account_id).or_default();
            for room_id in room_ids_in_direct_map(&content) {
                ids.insert(room_id.to_owned());
            }
        }
        Ok(out)
    }

    /// Rebuild `room_summaries` for one account from `events`.
    ///
    /// Deletes the account's existing summary rows and re-inserts them with
    /// the same `DISTINCT ON` shape the migration used, so a drifted row
    /// (or a forgotten write-path hook) can be repaired without restarting.
    /// Display and visibility are refreshed from `room_state` in the **same
    /// transaction** (issue #211) so a concurrent `list_rooms` cannot observe
    /// rebuilt rows with the column defaults. Not on the request path —
    /// `list_rooms` reads whatever is already persisted. Returns the number of
    /// summary rows written.
    pub async fn rebuild_room_summaries(&self, account_id: Uuid) -> Result<u64, StoreError> {
        self.rebuild_room_summaries_for(account_id, None).await
    }

    pub(crate) async fn rebuild_room_summaries_for(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
    ) -> Result<u64, StoreError> {
        let mut tx: Transaction<'_, Postgres> = self.maintenance_pool.begin().await?;
        // The SDK display name (ADR 0118) is not derivable from `events`, and
        // a purge's per-room rebuild raises no SDK hint to rewrite it, so
        // carry it across the rebuild instead of leaving NULL until the sweep.
        sqlx_core::query::query(
            "CREATE TEMP TABLE rebuilt_display_names ON COMMIT DROP AS \
             SELECT room_id, display_name FROM room_summaries \
             WHERE account_id = $1 AND ($2::text IS NULL OR room_id = $2) \
               AND display_name IS NOT NULL",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&mut *tx)
        .await?;
        sqlx_core::query::query(
            "DELETE FROM room_summaries WHERE account_id = $1 \
             AND ($2::text IS NULL OR room_id = $2)",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&mut *tx)
        .await?;
        let content = sqlx_core::query::query(
            "INSERT INTO room_summaries ( \
                 account_id, room_id, last_activity_ts, last_event_id, \
                 last_event_row_id, last_activity_is_content \
             ) \
             SELECT DISTINCT ON (account_id, room_id) \
                 account_id, room_id, origin_ts, event_id, id, TRUE \
             FROM events \
             WHERE account_id = $1 AND ($2::text IS NULL OR room_id = $2) AND decrypted_body_text IS NOT NULL \
             ORDER BY account_id, room_id, origin_ts DESC, id DESC",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&mut *tx)
        .await?;
        let fallback = sqlx_core::query::query(
            "INSERT INTO room_summaries ( \
                 account_id, room_id, last_activity_ts, last_event_id, \
                 last_event_row_id, last_activity_is_content \
             ) \
             SELECT DISTINCT ON (e.account_id, e.room_id) \
                 e.account_id, e.room_id, e.origin_ts, e.event_id, e.id, FALSE \
             FROM events e \
             WHERE e.account_id = $1 AND ($2::text IS NULL OR e.room_id = $2) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM room_summaries s \
                   WHERE s.account_id = e.account_id AND s.room_id = e.room_id \
               ) \
             ORDER BY e.account_id, e.room_id, e.origin_ts DESC, e.id DESC",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&mut *tx)
        .await?;
        // Same plpgsql function the live write path uses, so display /
        // visibility cannot drift from a second SQL copy. Inside this
        // transaction so a concurrent list_rooms cannot observe rebuilt
        // rows with the column defaults (hidden_left / hidden_tombstoned
        // false) before refresh runs (issue #211).
        sqlx_core::query::query(
            "SELECT refresh_room_summary_display(account_id, room_id) \
             FROM room_summaries WHERE account_id = $1 AND ($2::text IS NULL OR room_id = $2)",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&mut *tx)
        .await?;
        sqlx_core::query::query(
            "UPDATE room_summaries s SET display_name = r.display_name \
             FROM rebuilt_display_names r \
             WHERE s.account_id = $1 AND s.room_id = r.room_id",
        )
        .bind(account_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(content.rows_affected() + fallback.rows_affected())
    }

    /// Copy current `room_state` display / visibility onto one summary row.
    /// No-op if the room has no summary yet (no events). Used after a watched
    /// state write and after inserting a brand-new summary.
    pub async fn refresh_room_summary_display(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query("SELECT refresh_room_summary_display($1, $2)")
            .bind(account_id)
            .bind(room_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod parse_tests {
    use serde_json::json;

    use super::{parse_room_tags, room_ids_in_direct_map, room_list_overlap_for, RoomTag};

    #[test]
    fn room_list_overlap_is_four_maintenance_timeouts_with_a_floor() {
        assert_eq!(room_list_overlap_for(120), chrono::Duration::minutes(15));
        assert_eq!(room_list_overlap_for(225), chrono::Duration::minutes(15));
        assert_eq!(room_list_overlap_for(226), chrono::Duration::seconds(904));
        assert_eq!(room_list_overlap_for(3_600), chrono::Duration::hours(4));
    }

    #[test]
    fn parse_room_tags_reads_name_and_optional_order() {
        let content = json!({
            "tags": {
                "m.favourite": { "order": 0.25 },
                "u.work": {}
            }
        });
        assert_eq!(
            parse_room_tags(Some(content)),
            vec![
                RoomTag {
                    name: "m.favourite".to_owned(),
                    order: Some(0.25),
                },
                RoomTag {
                    name: "u.work".to_owned(),
                    order: None,
                },
            ]
        );
    }

    #[test]
    fn parse_room_tags_treats_missing_or_malformed_as_untagged() {
        assert!(parse_room_tags(None).is_empty());
        assert!(parse_room_tags(Some(json!({}))).is_empty());
        assert!(parse_room_tags(Some(json!({ "tags": null }))).is_empty());
        assert!(parse_room_tags(Some(json!({ "tags": "nope" }))).is_empty());
    }

    #[test]
    fn direct_map_collects_room_ids_from_every_array() {
        let content = json!({
            "@alice:localhost": ["!dm:localhost", "!group:localhost"],
            "@bob:localhost": ["!dm:localhost"],
            "@carol:localhost": "not-an-array"
        });
        let mut ids: Vec<_> = room_ids_in_direct_map(&content).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids, vec!["!dm:localhost", "!group:localhost"]);
    }
}
