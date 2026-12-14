//! ADR 0137. A complete homeserver answer lives beside the lazy projection.
//! The same membership epoch owns its status and all of its rows.
use serde::Serialize;
use sqlx_core::{query::query, row::Row, types::Json};
use sqlx_postgres::{PgConnection, PgRow};
use uuid::Uuid;

use crate::{DetailKind, DetailOutcome, DetailRow, ProjectedMember, Store, StoreError};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SnapshotMember {
    pub state_key: String,
    pub event_id: String,
    pub origin_ts: i64,
    pub membership: String,
    pub sender: Option<String>,
    pub redacted: bool,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

pub struct MemberListing {
    pub members: Vec<ProjectedMember>,
    /// A redacted join permits cached membership and role reads only.
    pub joined: bool,
    pub eligible: bool,
    pub snapshot: Option<DetailRow>,
}

/// Called with the acquisition row locked. Compare before inserting so even
/// row locks on unchanged members are avoided. A same-event redaction is
/// monotonic, including when a request started before local repair.
pub(super) async fn reconcile(
    conn: &mut PgConnection,
    account_id: Uuid,
    room_id: &str,
    outcome: &DetailOutcome,
) -> Result<bool, StoreError> {
    let rows = match outcome {
        DetailOutcome::Members { rows, .. } => rows.as_slice(),
        DetailOutcome::Answer {
            status: "too_large" | "forbidden",
            ..
        } => &[],
        _ => return Ok(false),
    };
    let changed: bool = sqlx_core::query_scalar::query_scalar(
        "WITH incoming AS MATERIALIZED (
             SELECT * FROM jsonb_to_recordset($3) AS i(
                 state_key text, event_id text, origin_ts bigint, membership text,
                 sender text, redacted boolean, display_name text, avatar_url text)
         ), removed AS (
             DELETE FROM room_member_snapshots m WHERE account_id = $1 AND room_id = $2
               AND NOT EXISTS (SELECT FROM incoming i WHERE i.state_key = m.state_key)
             RETURNING 1
         ), written AS (
             INSERT INTO room_member_snapshots AS m
                 (account_id, room_id, state_key, event_id, origin_ts, membership,
                  sender, redacted, display_name, avatar_url)
             SELECT $1, $2, i.* FROM incoming i
             LEFT JOIN room_member_snapshots old
               ON old.account_id = $1 AND old.room_id = $2 AND old.state_key = i.state_key
             WHERE old.event_id IS DISTINCT FROM i.event_id OR (i.redacted AND NOT old.redacted)
             ON CONFLICT (account_id, room_id, state_key) DO UPDATE SET
                 event_id = excluded.event_id, origin_ts = excluded.origin_ts,
                 membership = excluded.membership, sender = excluded.sender,
                 redacted = excluded.redacted, display_name = excluded.display_name,
                 avatar_url = excluded.avatar_url
             WHERE m.event_id <> excluded.event_id OR (excluded.redacted AND NOT m.redacted)
             RETURNING 1
         ) SELECT EXISTS (SELECT FROM removed) OR EXISTS (SELECT FROM written)",
    )
    .bind(account_id)
    .bind(room_id)
    .bind(Json(rows))
    .fetch_one(conn)
    .await?;
    Ok(changed)
}

impl Store {
    /// Read coverage and the corresponding users from one MVCC snapshot,
    /// including when a refresh or leave commits between the queries.
    pub async fn member_listing(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<MemberListing, StoreError> {
        let mut tx = self.read_pool.begin().await?;
        query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let mut details =
            Self::read_details(&mut tx, account_id, room_id, &[DetailKind::Members]).await?;
        let joined =
            details.eligible || Self::can_read_cached_members(&mut tx, account_id, room_id).await?;
        let snapshot = details.rows.pop().filter(|_| joined);
        let available = snapshot
            .as_ref()
            .and_then(|row| row.value_status.as_deref())
            == Some("available");
        let members = query(
            "WITH merged AS (
                SELECT state_key,
                    CASE WHEN use_snapshot THEN s.membership ELSE p.content->>'membership' END AS membership,
                    CASE WHEN use_snapshot THEN s.display_name
                         WHEN jsonb_typeof(p.content->'displayname') = 'string' THEN p.content->>'displayname' END AS display_name,
                    CASE WHEN use_snapshot THEN s.avatar_url
                         WHEN jsonb_typeof(p.content->'avatar_url') = 'string' THEN p.content->>'avatar_url' END AS avatar_url,
                    CASE WHEN use_snapshot THEN s.redacted OR (p.event_id = s.event_id AND p.redacted)
                         ELSE p.redacted OR (p.event_id = s.event_id AND s.redacted) END AS redacted
                FROM (SELECT * FROM room_state WHERE account_id = $1 AND room_id = $2
                      AND event_type = 'm.room.member') p
                FULL JOIN (SELECT * FROM room_member_snapshots WHERE account_id = $1 AND room_id = $2 AND $3) s
                    USING (state_key)
                CROSS JOIN LATERAL (SELECT p.origin_ts IS NULL OR s.origin_ts >= p.origin_ts AS use_snapshot) winner
             )
             SELECT state_key, membership,
                    CASE WHEN redacted IS DISTINCT FROM true THEN display_name END AS display_name,
                    CASE WHEN redacted IS DISTINCT FROM true THEN avatar_url END AS avatar_url
             FROM merged WHERE membership IN ('join', 'invite', 'knock', 'ban')"
        )
        .bind(account_id).bind(room_id).bind(available)
        .try_map(|row: PgRow| {
            Ok(ProjectedMember {
                user_id: row.try_get("state_key")?,
                membership: row.try_get("membership")?,
                display_name: row.try_get("display_name")?,
                avatar_url: row.try_get("avatar_url")?,
            })
        }).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(MemberListing {
            members,
            joined,
            eligible: details.eligible,
            snapshot,
        })
    }

    /// Only changed member events need the indexed winner probe. A matching
    /// redaction strips the profile even when the snapshot wins the tie.
    pub async fn member_change_visible(
        &self,
        state: &crate::RoomStateUpsert<'_>,
        redacted: bool,
    ) -> Result<bool, StoreError> {
        Ok(sqlx_core::query_scalar::query_scalar(
            "SELECT NOT EXISTS (SELECT FROM room_member_snapshots
             WHERE account_id = $1 AND room_id = $2 AND state_key = $3 AND origin_ts >= $5
               AND NOT ($6 AND event_id = $4))",
        )
        .bind(state.account_id)
        .bind(state.room_id)
        .bind(state.state_key)
        .bind(state.event_id)
        .bind(state.origin_ts)
        .bind(redacted)
        .fetch_one(&self.pool)
        .await?)
    }
}
