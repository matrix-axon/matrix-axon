//! Room state and account data: the resolved, current-value projections.
//!
//! Where [`events`](crate::events) is an append-only log, these two tables hold
//! the *latest* value of each addressable piece of room state and account data,
//! upserted in place as syncs arrive. `axon-sync` writes them from the SDK's
//! state-event and account-data handlers; reads are point lookups (room name,
//! topic, members, fully-read markers, …). See ADR 0016.

use serde_json::Value;
use sqlx_core::row::Row;
use sqlx_postgres::{PgRow, Postgres};
use uuid::Uuid;

use crate::{Store, StoreError};

/// The `room_id` sentinel for global (account-wide) account data. A real Matrix
/// room id always starts with `!`, so the empty string is unambiguous. See the
/// `account_data` migration.
pub(crate) const GLOBAL_SCOPE: &str = "";

pub const STATE_REDACTION_PAGE_SIZE: usize = 32;

/// Singleton state types whose current value is cached on `room_summaries`
/// (ADR 0095). `state_key` must be `""`.
fn summary_display_state(event_type: &str, state_key: &str) -> bool {
    state_key.is_empty()
        && matches!(
            event_type,
            "m.room.name"
                | "m.room.topic"
                | "m.room.avatar"
                | "m.room.canonical_alias"
                | "m.room.create"
                | "m.room.tombstone"
        )
}

/// Current membership fields needed for a page, with redacted profile data removed.
#[derive(Debug, Clone)]
pub struct ProjectedMember {
    pub user_id: String,
    pub membership: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

/// Changes made by a current room-state write.
#[derive(Debug)]
pub struct RoomStateChanges {
    pub changed: bool,
    /// A third-party membership change can affect the space graph.
    /// Missing creation state is treated as a possible space.
    pub space_member_changed: bool,
    /// Stored events that this write's authority proved redacted, and that may
    /// have counted toward a poll. Independent of `changed`.
    pub redacted_poll_events: Vec<String>,
}

/// One candidate in a room's redaction stream. A recorded timeline proof
/// stays valid even if the moderator has since been demoted.
pub struct MemberRedaction {
    pub arrival: i64,
    pub proven: bool,
    /// None for an unrelated or already repaired target. Still advance the cursor.
    pub state: Option<UnappliedStateRedaction>,
}

/// A current tuple and the stored redaction event that targets it
/// (see [`Store::unapplied_room_state_redactions`]).
#[derive(Debug, Clone)]
pub struct UnappliedStateRedaction {
    /// Matrix state event type and state key.
    pub event_type: String,
    pub state_key: String,
    /// The current tuple's event ID, which the redaction targets.
    pub event_id: String,
    /// The current tuple's sender.
    pub sender: String,
    /// The current tuple's `origin_server_ts` in milliseconds.
    pub origin_ts: i64,
    /// The current tuple's stored content.
    pub content: Option<Value>,
    /// The redaction event as stored in `events.raw_event`.
    pub redaction: Value,
    /// The redaction's row ID, which orders the redactions of one event.
    pub arrival: i64,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for UnappliedStateRedaction {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(Self {
            event_type: row.try_get("event_type")?,
            state_key: row.try_get("state_key")?,
            event_id: row.try_get("event_id")?,
            sender: row.try_get("sender")?,
            origin_ts: row.try_get("origin_ts")?,
            content: row.try_get("content")?,
            redaction: row.try_get("redaction")?,
            arrival: row.try_get("id")?,
        })
    }
}

/// A single piece of current room state to upsert: the latest event holding the
/// `(room_id, event_type, state_key)` tuple for an account.
pub struct RoomStateUpsert<'a> {
    /// Axon account this state belongs to.
    pub account_id: Uuid,
    /// Matrix room ID.
    pub room_id: &'a str,
    /// State event type, e.g. `m.room.name`, `m.room.member`.
    pub event_type: &'a str,
    /// State key: `""` for singletons (`m.room.name`), the target user id for
    /// `m.room.member`, etc.
    pub state_key: &'a str,
    /// The event id currently holding this state tuple.
    pub event_id: &'a str,
    /// Matrix user ID of the sender that set this state.
    pub sender: &'a str,
    /// `origin_server_ts` in milliseconds — the freshness guard.
    pub origin_ts: i64,
    /// The state event `content`, when retained. Redacted events may still
    /// contain an empty object or retained fields; `None` is not a redaction flag.
    pub content: Option<Value>,
}

impl RoomStateUpsert<'_> {
    /// A leave or ban of this account, shared by ingestion and durable cleanup.
    pub fn is_local_departure(&self, local_user_id: Option<&str>) -> bool {
        self.event_type == "m.room.member"
            && local_user_id == Some(self.state_key)
            && matches!(
                self.content
                    .as_ref()
                    .and_then(|c| c.get("membership"))
                    .and_then(Value::as_str),
                Some("leave" | "ban")
            )
    }
}

/// Positive redaction evidence. An absent SDK marker does not prove that a
/// homeserver supplied original rather than pruned/censored content.
#[derive(Clone, Copy, Debug)]
pub enum RoomStateRedaction<'a> {
    Unknown,
    Redacted { event_id: Option<&'a str> },
}

impl<'a> RoomStateRedaction<'a> {
    fn columns(self) -> (Option<bool>, Option<&'a str>) {
        match self {
            Self::Unknown => (None, None),
            Self::Redacted { event_id } => (Some(true), event_id),
        }
    }
}

/// One resolved room-state row as read back from the store.
#[derive(Debug, Clone)]
pub struct RoomStateRow {
    /// Matrix room ID.
    pub room_id: String,
    /// State event type.
    pub event_type: String,
    /// State key (`""` for singletons).
    pub state_key: String,
    /// The event id currently holding this tuple.
    pub event_id: String,
    /// Sender that set this state.
    pub sender: String,
    /// `origin_server_ts` in milliseconds.
    pub origin_ts: i64,
    /// The retained state `content`; absence does not establish redaction.
    pub content: Option<Value>,
    /// Positive SDK redaction evidence; legacy rows have no evidence.
    pub redacted: Option<bool>,
    /// Redaction event ID, when supplied with a redacted state event.
    pub redaction_event_id: Option<String>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for RoomStateRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(RoomStateRow {
            room_id: row.try_get("room_id")?,
            event_type: row.try_get("event_type")?,
            state_key: row.try_get("state_key")?,
            event_id: row.try_get("event_id")?,
            sender: row.try_get("sender")?,
            origin_ts: row.try_get("origin_ts")?,
            content: row.try_get("content")?,
            redacted: row.try_get("redacted")?,
            redaction_event_id: row.try_get("redaction_event_id")?,
        })
    }
}

/// A detail-read state row whose content was bounded in PostgreSQL before
/// transfer/JSON decoding. Oversized content is withheld without losing the
/// event's provenance; it must not be mistaken for absent or redacted state.
#[derive(Debug, Clone)]
pub struct RoomMetadataStateRow {
    pub state: RoomStateRow,
    pub oversized: bool,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for RoomMetadataStateRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        Ok(Self {
            state: RoomStateRow::from_row(row)?,
            oversized: row.try_get("oversized")?,
        })
    }
}

/// Columns selected for a [`RoomStateRow`].
const ROOM_STATE_COLUMNS: &str =
    "room_id, event_type, state_key, event_id, sender, origin_ts, content, redacted, redaction_event_id";

/// A piece of account data to upsert. `room_id = None` is global (account-wide)
/// account data; `Some(room_id)` scopes it to a room.
pub struct AccountDataUpsert<'a> {
    /// Axon account this data belongs to.
    pub account_id: Uuid,
    /// `Some(room_id)` for per-room data, `None` for global.
    pub room_id: Option<&'a str>,
    /// Account-data event type, e.g. `m.push_rules`, `m.fully_read`, `m.tag`.
    pub event_type: &'a str,
    /// The account-data `content`.
    pub content: Value,
}

/// One account-data row as read back from the store.
#[derive(Debug, Clone)]
pub struct AccountDataRow {
    /// `Some(room_id)` for per-room data, `None` for global.
    pub room_id: Option<String>,
    /// Account-data event type.
    pub event_type: String,
    /// The account-data `content`.
    pub content: Value,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for AccountDataRow {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        let room_id: String = row.try_get("room_id")?;
        Ok(AccountDataRow {
            // Map the '' sentinel back to None at the API boundary.
            room_id: (room_id != GLOBAL_SCOPE).then_some(room_id),
            event_type: row.try_get("event_type")?,
            content: row.try_get("content")?,
        })
    }
}

impl Store {
    /// Upsert the current value of a room-state tuple. Idempotent in the
    /// re-delivery sense and **freshness-guarded**: an incoming event with an
    /// `origin_ts` older than the stored one is ignored, so a replay of historical
    /// state can never clobber newer state. Equal timestamps overwrite (harmless;
    /// they carry the same resolved value). `updated_at` is maintained by trigger.
    ///
    /// Callers that already know the account MXID should use
    /// [`Self::upsert_room_state_for_local_user`] so a busy room's other
    /// members do not each pay a `room_summaries` refresh (ADR 0095).
    pub async fn upsert_room_state(&self, s: &RoomStateUpsert<'_>) -> Result<(), StoreError> {
        self.upsert_room_state_for_local_user(s, None).await
    }

    /// [`Self::upsert_room_state`] with the account's MXID, when the caller
    /// already has it (the sync engine's `PersistContext::local_user_id`).
    ///
    /// `m.room.member` refreshes `hidden_left` only when `state_key` equals
    /// that id. Passing `None` never refreshes on member events — tests that
    /// drive leave/ban through this type pass `Some(account_user_id)`.
    pub async fn upsert_room_state_for_local_user(
        &self,
        s: &RoomStateUpsert<'_>,
        local_user_id: Option<&str>,
    ) -> Result<(), StoreError> {
        self.upsert_room_state_with_purge(s, local_user_id, false)
            .await
    }

    /// Persist local leave/ban state and its purge intent atomically when enabled.
    /// An enqueue failure rolls back the membership write; stale state cannot
    /// advance an intent. Notification happens only after the transaction commits.
    pub async fn upsert_room_state_with_purge(
        &self,
        s: &RoomStateUpsert<'_>,
        local_user_id: Option<&str>,
        purge_on_leave: bool,
    ) -> Result<(), StoreError> {
        self.upsert_room_state_with_redaction_and_purge(
            s,
            local_user_id,
            RoomStateRedaction::Unknown,
            purge_on_leave,
        )
        .await
        .map(drop)
    }

    /// Persist SDK-observed redaction evidence with the state tuple atomically.
    /// Evidence and retained content are monotonic for the same event ID, so an
    /// original replay cannot resurrect content after a redacted delivery.
    /// A different replacement event starts with its own evidence.
    pub async fn upsert_room_state_with_redaction(
        &self,
        s: &RoomStateUpsert<'_>,
        local_user_id: Option<&str>,
        evidence: RoomStateRedaction<'_>,
    ) -> Result<(), StoreError> {
        self.upsert_room_state_with_redaction_and_purge(s, local_user_id, evidence, false)
            .await
            .map(drop)
    }

    /// Persist redaction evidence and atomically enqueue cleanup for local leaves.
    ///
    /// Reports whether the stored tuple changed: it was inserted, or its event,
    /// content, or redaction evidence differs from what was stored. An
    /// identical rewrite or a write the freshness guard refused is `false`
    /// (ADR 0126 decision 5). The comparison reads the prior row from the
    /// statement's snapshot, so a concurrent write to the same tuple can make
    /// both writers report a change. A changed third-party member also checks
    /// the parent space's stored type in the same statement. An unknown room
    /// type invalidates conservatively because creation state can arrive
    /// while that membership write is in flight.
    pub async fn upsert_room_state_with_redaction_and_purge(
        &self,
        s: &RoomStateUpsert<'_>,
        local_user_id: Option<&str>,
        evidence: RoomStateRedaction<'_>,
        purge_on_leave: bool,
    ) -> Result<RoomStateChanges, StoreError> {
        let (redacted, redaction_event_id) = evidence.columns();
        let purge = purge_on_leave && s.is_local_departure(local_user_id);
        let own_membership = s.event_type == "m.room.member" && local_user_id == Some(s.state_key);
        let other_membership = s.event_type == "m.room.member" && !own_membership;
        let query = sqlx_core::query_as::query_as::<Postgres, (bool, bool, bool)>(
            "WITH prior AS MATERIALIZED (\
                 SELECT event_id, sender, origin_ts, content, redacted, redaction_event_id \
                 FROM room_state \
                 WHERE account_id = $1 AND room_id = $2 AND event_type = $3 AND state_key = $4\
             ), written AS (\
             INSERT INTO room_state \
             (account_id, room_id, event_type, state_key, event_id, sender, origin_ts, content, redacted, redaction_event_id) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (account_id, room_id, event_type, state_key) DO UPDATE SET \
               event_id = EXCLUDED.event_id, \
               sender = EXCLUDED.sender, \
               origin_ts = EXCLUDED.origin_ts, \
               content = CASE WHEN room_state.event_id = EXCLUDED.event_id \
                   AND room_state.redacted = true AND EXCLUDED.redacted IS DISTINCT FROM true \
                   THEN room_state.content ELSE EXCLUDED.content END, \
               redacted = CASE WHEN room_state.event_id = EXCLUDED.event_id \
                   THEN CASE WHEN room_state.redacted = true THEN true \
                        ELSE COALESCE(EXCLUDED.redacted, room_state.redacted) END \
                   ELSE EXCLUDED.redacted END, \
               redaction_event_id = CASE WHEN room_state.event_id = EXCLUDED.event_id \
                   THEN COALESCE(room_state.redaction_event_id, EXCLUDED.redaction_event_id) \
                   ELSE EXCLUDED.redaction_event_id END \
             WHERE EXCLUDED.origin_ts >= room_state.origin_ts \
             RETURNING event_id, sender, origin_ts, content, redacted, redaction_event_id\
             ), changed AS MATERIALIZED (\
                 SELECT 1 FROM written w WHERE NOT EXISTS (SELECT 1 FROM prior p WHERE \
                     (p.event_id, p.sender, p.origin_ts, p.content, p.redacted, p.redaction_event_id) \
                     IS NOT DISTINCT FROM \
                     (w.event_id, w.sender, w.origin_ts, w.content, w.redacted, w.redaction_event_id))\
             ) SELECT EXISTS (SELECT 1 FROM written), EXISTS (SELECT 1 FROM changed), \
                 CASE WHEN $11::boolean AND EXISTS (SELECT 1 FROM changed) \
                 THEN COALESCE((SELECT creation.content->>'type' IS NOT DISTINCT FROM 'm.space' \
                          FROM room_state creation WHERE creation.account_id = $1 AND creation.room_id = $2 \
                            AND creation.event_type = 'm.room.create' AND creation.state_key = ''), true) \
                 ELSE false END",
        )
        .bind(s.account_id)
        .bind(s.room_id)
        .bind(s.event_type)
        .bind(s.state_key)
        .bind(s.event_id)
        .bind(s.sender)
        .bind(s.origin_ts)
        .bind(&s.content)
        .bind(redacted)
        .bind(redaction_event_id)
        .bind(other_membership);
        let authority = s.state_key.is_empty()
            && matches!(s.event_type, "m.room.power_levels" | "m.room.create");
        let mut redacted_poll_events = Vec::new();
        let (_, changed, space_member_changed) = if purge || authority || own_membership {
            let mut tx = self.pool.begin().await?;
            if authority || purge {
                crate::event_visibility::lock_redaction_scope(&mut tx, s.account_id, s.room_id)
                    .await?;
            }
            // Any accepted leave write advances the purge, including a replay.
            let outcome = query.fetch_one(&mut *tx).await?;
            let (written, changed, _) = outcome;
            if written && authority {
                // A second statement sees the newly written authority state.
                let proofs = crate::event_visibility::capture_room_redaction_proofs();
                redacted_poll_events = sqlx_core::query_scalar::query_scalar(&proofs)
                    .bind(s.account_id)
                    .bind(s.room_id)
                    .fetch_all(&mut *tx)
                    .await?;
            }
            if written && purge {
                Self::room_purge_watermark(s.account_id, s.room_id, true, &mut tx).await?;
            }
            if own_membership && changed {
                // Any new own member event starts a new membership epoch (ADR
                // 0126), which fences in-flight acquisition and clears its
                // cache. A leave also flips `hidden_left`, but a kick and
                // rejoin that sync delivers as one new join event does not.
                // The advance commits with the event, so no result can commit
                // for the old epoch once the event is visible, and a failure
                // between the two cannot leave the event without its epoch.
                sqlx_core::query::query(
                    "UPDATE room_summaries \
                     SET membership_epoch = nextval('room_membership_epoch_seq') \
                     WHERE account_id = $1 AND room_id = $2",
                )
                .bind(s.account_id)
                .bind(s.room_id)
                .execute(&mut *tx)
                .await?;
                // The epoch trigger deletes the room's discovery and
                // room-summary refresh rows (ADR 0128 decision 6), but a
                // first join may have no summary row to advance yet; synced
                // state is authoritative from here.
                sqlx_core::query::query(
                    "WITH refresh AS (DELETE FROM room_discovery_refresh \
                         WHERE account_id = $1 AND room_id = $2) \
                     DELETE FROM room_discovery WHERE account_id = $1 AND room_id = $2",
                )
                .bind(s.account_id)
                .bind(s.room_id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            if written && purge {
                self.purge_wakeup.notify_one();
                tracing::info!(account_id = %s.account_id, room_id = %s.room_id, "queued room purge with local leave state");
            }
            outcome
        } else {
            query.fetch_one(&self.pool).await?
        };
        if summary_display_state(s.event_type, s.state_key) || own_membership {
            self.refresh_room_summary_display(s.account_id, s.room_id)
                .await?;
        }
        Ok(RoomStateChanges {
            changed,
            space_member_changed,
            redacted_poll_events,
        })
    }

    /// Read a single resolved room-state tuple, or `None` if unset.
    pub async fn room_state(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_type: &str,
        state_key: &str,
    ) -> Result<Option<RoomStateRow>, StoreError> {
        let sql = format!(
            "SELECT {ROOM_STATE_COLUMNS} FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_type = $3 AND state_key = $4"
        );
        let row = sqlx_core::query_as::query_as::<Postgres, RoomStateRow>(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(event_type)
            .bind(state_key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    /// Fixed singleton detail read with content capped before transfer/decoding.
    /// Redaction evidence and retained fields come from the shared projection,
    /// never from the mere existence of a redaction row in the timeline log.
    /// The transfer cap still does not bound PostgreSQL detoast/rendering work.
    pub async fn room_metadata_states(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_types: &[&str],
    ) -> Result<Vec<RoomMetadataStateRow>, StoreError> {
        let rows = sqlx_core::query_as::query_as::<Postgres, RoomMetadataStateRow>(
            "WITH sized AS MATERIALIZED (\
                 SELECT room_id, event_type, state_key, event_id, sender, origin_ts, content, \
                        redacted, redaction_event_id, \
                        COALESCE(octet_length(content::text) > 131072, false) AS oversized \
                 FROM room_state \
                 WHERE account_id = $1 AND room_id = $2 AND state_key = '' \
                   AND event_type = ANY($3)\
             ) \
             SELECT room_id, event_type, state_key, event_id, sender, origin_ts, \
                    CASE WHEN oversized THEN NULL ELSE content END AS content, oversized, \
                    redacted, redaction_event_id FROM sized ORDER BY event_type",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_types)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Keyset-page room IDs. State repair can also request a cheap partial
    /// index probe for space links or possible membership redactions.
    pub async fn state_reconciliation_rooms(
        &self,
        account_id: Uuid,
        after: &str,
        include_keyed_state: bool,
    ) -> Result<Vec<(String, bool)>, StoreError> {
        let mut tx = self.reconciliation_transaction().await?;
        let rooms = sqlx_core::query_as::query_as::<Postgres, (String, bool)>(
            "SELECT summary.room_id, CASE WHEN $3::boolean THEN EXISTS (\
                 SELECT 1 FROM room_state s WHERE s.account_id = $1 AND s.room_id = summary.room_id \
                   AND s.event_type IN ('m.space.child', 'm.space.parent') \
                   AND s.redacted IS DISTINCT FROM true) OR EXISTS (\
                 SELECT 1 FROM events r WHERE r.account_id = $1 AND r.room_id = summary.room_id \
                   AND r.event_type = 'm.room.redaction' AND r.redacts IS NOT NULL) ELSE false END \
             FROM room_summaries summary WHERE summary.account_id = $1 AND summary.room_id > $2 \
             ORDER BY summary.room_id LIMIT 4",
        )
        .bind(account_id)
        .bind(after)
        .bind(include_keyed_state)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rooms)
    }

    /// Match a live redaction target against a fixed set of singleton types,
    /// keyed space links and image packs, or an unredacted member tuple. The
    /// keyed types are probed apart so that each uses its own partial index.
    pub async fn is_state_reconciliation_target(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_id: &str,
        event_types: &[&str],
    ) -> Result<bool, StoreError> {
        sqlx_core::query_scalar::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3 \
               AND state_key = '' AND event_type = ANY($4)) \
             OR EXISTS (SELECT 1 FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3 \
               AND event_type IN ('m.space.child', 'm.space.parent')) \
             OR EXISTS (SELECT 1 FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3 \
               AND event_type IN ('m.room.image_pack', 'im.ponies.room_emotes')) \
             OR EXISTS (SELECT 1 FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3 \
               AND event_type = 'm.room.member' AND redacted IS DISTINCT FROM true)
             OR EXISTS (SELECT 1 FROM room_member_snapshots
             WHERE account_id = $1 AND room_id = $2 AND event_id = $3
               AND NOT redacted AND sender IS NOT NULL)",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_id)
        .bind(event_types)
        .fetch_one(&self.pool)
        .await
        .map_err(Into::into)
    }

    /// Mirror a redacted SDK state form into existing current tuples,
    /// including a matching acquired membership when sync lacks the event.
    /// The event-ID predicate is the concurrency guard against a replacement,
    /// purge, or account teardown while the SDK cache read was in flight.
    /// This does not insert state or advance freshness from historical data.
    /// No timestamp/order guard is needed: only the same immutable event ID
    /// can be repaired. An older SDK event cannot affect a newer current tuple.
    pub async fn reconcile_redacted_room_state(
        &self,
        s: &RoomStateUpsert<'_>,
        redaction_event_id: Option<&str>,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx_core::query::query(
            "UPDATE room_state SET content = $6, redacted = true, \
                 redaction_event_id = COALESCE(redaction_event_id, $7) \
             WHERE account_id = $1 AND room_id = $2 AND event_type = $3 \
               AND state_key = $4 AND event_id = $5 \
               AND (redacted IS DISTINCT FROM true OR content IS DISTINCT FROM $6 \
                    OR (redaction_event_id IS NULL AND $7::text IS NOT NULL))",
        )
        .bind(s.account_id)
        .bind(s.room_id)
        .bind(s.event_type)
        .bind(s.state_key)
        .bind(s.event_id)
        .bind(&s.content)
        .bind(redaction_event_id)
        .execute(&mut *tx)
        .await?;
        let mut changed = result.rows_affected() != 0;
        if s.event_type == "m.room.member" {
            changed |= sqlx_core::query::query(
                "UPDATE room_member_snapshots SET redacted = true, display_name = NULL, avatar_url = NULL
                 WHERE account_id = $1 AND room_id = $2 AND state_key = $3 AND event_id = $4
                   AND NOT redacted AND sender IS NOT NULL"
            ).bind(s.account_id).bind(s.room_id).bind(s.state_key).bind(s.event_id)
                .execute(&mut *tx).await?.rows_affected() != 0;
        }
        if changed && summary_display_state(s.event_type, s.state_key) {
            sqlx_core::query::query("SELECT refresh_room_summary_display($1, $2)")
                .bind(s.account_id)
                .bind(s.room_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(changed)
    }

    /// A bounded page of current singleton, space-link or image-pack tuples of
    /// `event_types` targeted by a known redaction, with that redaction's
    /// raw event. Repair uses it for state the SDK cache never held (ADR 0126):
    /// the caller applies the same redaction the SDK store would have applied.
    /// Each redaction of a tuple is its own row, in arrival order: only the
    /// caller can tell which may be applied, so one that may not must never
    /// hide a later one. `after` is the last row's type, state key and arrival.
    /// Tuples over 128 KiB and redactions over 64 KiB are skipped before
    /// transfer, and the reconciliation deadlines bound the query.
    pub async fn unapplied_room_state_redactions(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_types: &[&str],
        after: Option<(&str, &str, i64)>,
    ) -> Result<Vec<UnappliedStateRedaction>, StoreError> {
        let mut tx = self.reconciliation_transaction().await?;
        let rows = sqlx_core::query_as::query_as::<Postgres, UnappliedStateRedaction>(
            "SELECT s.event_type, s.state_key, s.event_id, s.sender, s.origin_ts, s.content, r.raw_event AS redaction, r.id \
             FROM room_state s \
             CROSS JOIN LATERAL (\
                 SELECT rr.id, rr.raw_event FROM events rr \
                 WHERE rr.account_id = s.account_id AND rr.redacts = s.event_id \
                   AND rr.room_id = s.room_id AND rr.event_type = 'm.room.redaction' \
                   AND ((s.event_type, s.state_key) > ($4, $5) OR rr.id > $7) \
                   AND octet_length(rr.raw_event::text) <= 65536 \
                 ORDER BY rr.id LIMIT $6\
             ) r \
             WHERE s.account_id = $1 AND s.room_id = $2 \
               AND (s.state_key = '' OR s.event_type IN ('m.space.child', 'm.space.parent', \
                    'm.room.image_pack', 'im.ponies.room_emotes')) \
               AND (s.event_type, s.state_key) >= ($4, $5) \
               AND s.event_type = ANY($3) AND s.redacted IS DISTINCT FROM true \
               AND COALESCE(octet_length(s.content::text), 0) <= 131072 \
             ORDER BY s.event_type, s.state_key, r.id LIMIT $6",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(event_types)
        .bind(after.map_or("", |key| key.0))
        .bind(after.map_or("", |key| key.1))
        .bind(STATE_REDACTION_PAGE_SIZE as i64)
        .bind(after.map_or(0, |key| key.2))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Walk the room's partial redaction index newest first and probe the
    /// current member by event ID. The lateral limit keeps the lookup keyed
    /// even for a room with many members and no matching redactions.
    /// Each redaction gets its own position so an unauthorized one cannot
    /// hide a later authorized redaction of the same member.
    pub async fn unapplied_member_redactions(
        &self,
        account_id: Uuid,
        room_id: &str,
        before: Option<i64>,
    ) -> Result<Vec<MemberRedaction>, StoreError> {
        use sqlx_core::from_row::FromRow;
        let mut tx = self.reconciliation_transaction().await?;
        // Limit before matching, so even a long run of ordinary message
        // redactions advances in bounded steps. Only transfer matching JSON.
        let rows = sqlx_core::query::query(
            "SELECT r.id, s.*, CASE WHEN s.event_id IS NOT NULL THEN r.raw_event END AS redaction,
                    EXISTS (SELECT 1 FROM event_redaction_proofs p
                            WHERE p.account_id = $1 AND p.room_id = $2
                              AND p.redaction_event_id = r.event_id AND p.target_event_id = s.event_id) AS proven
             FROM (
                 SELECT id, event_id, redacts, raw_event FROM events
                 WHERE account_id = $1 AND room_id = $2 AND id < $3
                   AND event_type = 'm.room.redaction' AND redacts IS NOT NULL
                 ORDER BY id DESC LIMIT $4
             ) r LEFT JOIN LATERAL (
                 SELECT event_type, state_key, event_id, sender, origin_ts, content
                 FROM room_state
                 WHERE account_id = $1 AND room_id = $2 AND event_id = r.redacts
                   AND event_type = 'm.room.member' AND redacted IS DISTINCT FROM true
                   AND COALESCE(octet_length(content::text), 0) <= 131072
                   AND octet_length(r.raw_event::text) <= 65536
                 UNION ALL
                 SELECT 'm.room.member', state_key, event_id, sender, origin_ts,
                        jsonb_build_object('membership', membership)
                 FROM room_member_snapshots
                 WHERE account_id = $1 AND room_id = $2 AND event_id = r.redacts
                   AND NOT redacted AND sender IS NOT NULL
                   AND octet_length(r.raw_event::text) <= 65536
                 LIMIT 1
             ) s ON true ORDER BY r.id DESC",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(before.unwrap_or(i64::MAX))
        .bind(STATE_REDACTION_PAGE_SIZE as i64)
        .try_map(|row: PgRow| {
            Ok(MemberRedaction {
                arrival: row.try_get("id")?,
                proven: row.try_get("proven")?,
                state: row.try_get::<Option<&str>, _>("event_id")?
                    .map(|_| UnappliedStateRedaction::from_row(&row)).transpose()?,
            })
        })
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(rows)
    }

    /// Read every resolved state tuple of one type in a room, ordered by
    /// `state_key` — e.g. all `m.room.member` rows for a membership list.
    pub async fn room_state_of_type(
        &self,
        account_id: Uuid,
        room_id: &str,
        event_type: &str,
    ) -> Result<Vec<RoomStateRow>, StoreError> {
        let sql = format!(
            "SELECT {ROOM_STATE_COLUMNS} FROM room_state \
             WHERE account_id = $1 AND room_id = $2 AND event_type = $3 \
             ORDER BY state_key ASC"
        );
        let rows = sqlx_core::query_as::query_as::<Postgres, RoomStateRow>(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(event_type)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows)
    }

    /// Upsert a piece of account data, global or per-room. Last-write-wins:
    /// account-data events carry no timestamp, so unlike room state there is no
    /// freshness guard — the newest sync is authoritative. `updated_at` is
    /// maintained by trigger.
    pub async fn upsert_account_data(&self, d: &AccountDataUpsert<'_>) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "INSERT INTO account_data (account_id, room_id, event_type, content) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (account_id, room_id, event_type) DO UPDATE SET \
               content = EXCLUDED.content",
        )
        .bind(d.account_id)
        // Map None -> '' so global rows share one PK slot per type.
        .bind(d.room_id.unwrap_or(GLOBAL_SCOPE))
        .bind(d.event_type)
        .bind(&d.content)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Read one account-data value. `room_id = None` reads global data;
    /// `Some(room_id)` reads that room's data. `None` if unset.
    pub async fn account_data(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        event_type: &str,
    ) -> Result<Option<AccountDataRow>, StoreError> {
        let row = sqlx_core::query_as::query_as::<Postgres, AccountDataRow>(
            "SELECT room_id, event_type, content FROM account_data \
             WHERE account_id = $1 AND room_id = $2 AND event_type = $3",
        )
        .bind(account_id)
        .bind(room_id.unwrap_or(GLOBAL_SCOPE))
        .bind(event_type)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// Atomically add or update `tag` on this room's `m.tag` row (ADR 0103
    /// write-path upsert). Creates the row when missing. Returns the content
    /// that is now stored, so the caller can fan out `account_data.changed`
    /// without a second read. Concurrent writes to different tags on the same
    /// row serialize on the `ON CONFLICT DO UPDATE` row lock; `jsonb_set`
    /// then merges into whichever writer ran second.
    pub async fn apply_room_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
        order: Option<f64>,
    ) -> Result<Value, StoreError> {
        let info = match order {
            Some(order) => serde_json::json!({ "order": order }),
            None => serde_json::json!({}),
        };
        let row = sqlx_core::query::query(
            "INSERT INTO account_data (account_id, room_id, event_type, content) \
             VALUES ($1, $2, 'm.tag', jsonb_build_object('tags', jsonb_build_object($3::text, $4::jsonb))) \
             ON CONFLICT (account_id, room_id, event_type) DO UPDATE SET \
               content = jsonb_set( \
                 jsonb_set( \
                   COALESCE(account_data.content, '{}'::jsonb), \
                   '{tags}', \
                   CASE \
                     WHEN jsonb_typeof(account_data.content->'tags') = 'object' \
                       THEN account_data.content->'tags' \
                     ELSE '{}'::jsonb \
                   END, \
                   true \
                 ), \
                 ARRAY['tags', $3::text], \
                 $4::jsonb, \
                 true \
               ) \
             RETURNING content",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(tag)
        .bind(&info)
        .fetch_one(&self.pool)
        .await?;
        Ok(row.try_get("content")?)
    }

    /// Atomically remove `tag` from this room's `m.tag` row (ADR 0103
    /// write-path upsert). A room with no `m.tag` row is a no-op (`None`):
    /// unpinning something that was never pinned must not manufacture a row
    /// or a live frame. Returns the content now stored when a row existed.
    pub async fn remove_room_tag(
        &self,
        account_id: Uuid,
        room_id: &str,
        tag: &str,
    ) -> Result<Option<Value>, StoreError> {
        let row = sqlx_core::query::query(
            "UPDATE account_data SET \
               content = jsonb_set( \
                 CASE \
                   WHEN jsonb_typeof(content) = 'object' THEN content \
                   ELSE '{}'::jsonb \
                 END, \
                 '{tags}', \
                 CASE \
                   WHEN jsonb_typeof(content->'tags') = 'object' \
                     THEN (content->'tags') - $3::text \
                   ELSE '{}'::jsonb \
                 END, \
                 true \
               ) \
             WHERE account_id = $1 AND room_id = $2 AND event_type = 'm.tag' \
             RETURNING content",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(tag)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| row.try_get("content")).transpose()?)
    }
}
