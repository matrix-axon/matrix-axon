//! Durable room-scoped retries for the ADR 0147 bridge fixture.

use sqlx_core::{query::query, query_as::query_as, query_scalar::query_scalar};
use uuid::Uuid;

use crate::events::{PENDING_UTD_COLUMNS, TRUST_REFUSED_BATCH_SIZE};
use crate::{PendingUtd, Store, StoreError};

// Keep the partial index, reconciliation, upper bound and page filter aligned.
const MISMATCH: &str = "e.content IS NULL AND e.utd_reason = 'sender_not_trusted' \
    AND e.utd_reason_detail = 'mismatched_sender'";
const SAME_ROOM: &str = "e.account_id = b.account_id AND e.room_id = b.room_id";

/// A single page of a selection's retry. No locks span SDK calls.
/// Only this page can advance its checkpoint, even across clear and reselect.
#[derive(Debug)]
pub struct BridgeRetry {
    account_id: Uuid,
    pub room_id: String,
    retry_id: Uuid,
    through: i64,
    row_ids: Vec<i64>,
}

impl Store {
    /// When a bot's device or identity changes, schedule its selected rooms.
    /// Coalesce changes during a pass into one more pass from the beginning.
    /// The checkpoint reads retry_from under the same row lock as this update.
    /// On subscription, pass None to reconcile changes missed while offline.
    /// Only revisit selected rooms with mismatches outside the remaining pass.
    pub async fn queue_bridge_retries(
        &self,
        account_id: Uuid,
        bridges: Option<&[&str]>,
    ) -> Result<(), StoreError> {
        // A single bot can serve many rooms. Release the maintenance
        // connection and the selection locks after each bounded update.
        let sql = format!(
            "WITH selected AS ( \
                 SELECT b.room_id FROM room_bridges b \
                 WHERE b.account_id = $1 AND b.room_id > $3 \
                   AND (b.bridge_user_id = ANY($2) OR ($2 IS NULL AND EXISTS ( \
                       SELECT 1 FROM events e WHERE {SAME_ROOM} AND {MISMATCH} \
                         AND (b.retry_at IS NULL OR e.id <= b.retry_cursor OR e.id > b.retry_through)))) \
                 ORDER BY b.room_id LIMIT $4 FOR UPDATE \
             ), scheduled AS ( \
               UPDATE room_bridges b \
               SET retry_from = CASE WHEN retry_at IS NOT NULL THEN 0 END, \
                   retry_at = LEAST(retry_at, now()) \
               FROM selected WHERE b.account_id = $1 AND b.room_id = selected.room_id \
               RETURNING b.room_id \
             ) SELECT max(room_id) FROM scheduled HAVING count(*) = $4"
        );
        let mut after = String::new();
        loop {
            // PostgreSQL must compare the cursor under the same collation
            // as ORDER BY, which can differ from Rust string ordering.
            let next: Option<String> = query_scalar(&sql)
                .bind(account_id)
                .bind(bridges)
                .bind(&after)
                .bind(TRUST_REFUSED_BATCH_SIZE)
                .fetch_optional(&self.maintenance_pool)
                .await?;
            let Some(last) = next else { return Ok(()) };
            after = last;
        }
    }

    /// Rotate rooms after each page. Admission still rechecks the current
    /// recipient, policy and selection in the transaction that releases content.
    pub async fn next_bridge_retry(
        &self,
        account_id: Uuid,
    ) -> Result<Option<(BridgeRetry, Vec<PendingUtd>)>, StoreError> {
        // Pin the upper bound on the first page. A busy room must eventually
        // reach any earlier gap or trust change waiting in retry_from.
        let sql = format!(
            "SELECT room_id, retry_id, retry_cursor, COALESCE(retry_through, ( \
                 SELECT max(e.id) FROM events e WHERE {SAME_ROOM} AND {MISMATCH}), 0) FROM room_bridges b \
             JOIN accounts a USING (account_id) WHERE account_id = $1 \
               AND a.state = 'active' AND a.exclude_insecure_devices AND retry_at <= now() \
             ORDER BY retry_at, room_id LIMIT 1 FOR UPDATE OF b SKIP LOCKED"
        );
        let next: Option<(String, Uuid, i64, i64)> = query_as(&sql)
            .bind(account_id)
            .fetch_optional(&self.maintenance_pool)
            .await?;
        let Some((room_id, retry_id, cursor, through)) = next else {
            return Ok(None);
        };
        let sql = format!(
            "SELECT {PENDING_UTD_COLUMNS} FROM events e \
             WHERE account_id = $1 AND room_id = $2 AND id > $3 AND id <= $4 AND {MISMATCH} \
             ORDER BY id LIMIT $5"
        );
        let rows: Vec<PendingUtd> = query_as(&sql)
            .bind(account_id)
            .bind(&room_id)
            .bind(cursor)
            .bind(through)
            .bind(TRUST_REFUSED_BATCH_SIZE)
            .fetch_all(&self.maintenance_pool)
            .await?;
        let page = BridgeRetry {
            account_id,
            room_id,
            retry_id,
            through,
            row_ids: rows.iter().map(|r| r.id).collect(),
        };
        Ok(Some((page, rows)))
    }

    /// An empty page ends this pass. Revisit gaps after a delay, including
    /// cold rooms and failed writes. A trust change racing the last page sets
    /// retry_from to zero, so this update cannot consume the new request.
    pub async fn checkpoint_bridge_retry(
        &self,
        page: BridgeRetry,
        attempted_row_ids: &[i64],
    ) -> Result<bool, StoreError> {
        let attempted: std::collections::HashSet<_> = attempted_row_ids.iter().copied().collect();
        let first_gap = page.row_ids.iter().find(|id| !attempted.contains(*id));
        // The cursor is exclusive. Include the first failed row on resumption.
        let retry_from = first_gap.map(|id| id - 1);
        let result = query(
            "UPDATE room_bridges SET retry_id = gen_random_uuid(), \
                retry_cursor = COALESCE($4, retry_from, 0), \
                retry_through = CASE WHEN $4 IS NOT NULL THEN $6::bigint END, \
                retry_from = CASE WHEN $4 IS NOT NULL THEN LEAST(retry_from, $5) END, \
                retry_at = CASE WHEN $4 IS NOT NULL THEN now() \
                                WHEN retry_from IS NOT NULL THEN now() + interval '5 seconds' END \
             WHERE account_id = $1 AND room_id = $2 AND retry_id = $3",
        )
        .bind(page.account_id)
        .bind(page.room_id)
        .bind(page.retry_id)
        .bind(page.row_ids.last().copied())
        .bind(retry_from)
        .bind(page.through)
        .execute(&self.maintenance_pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: &str = "!room:localhost";
    const BOT: &str = "@bridge:localhost";

    async fn selection(store: &Store, count: i64) -> Uuid {
        let user = format!("@reader-{}:localhost", Uuid::new_v4());
        let account = store
            .upsert_account(&user, "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        store
            .set_exclude_insecure_devices(account, true)
            .await
            .unwrap();
        query(
            "INSERT INTO room_summaries (account_id,room_id,last_activity_ts,last_event_id, \
               last_event_row_id,last_activity_is_content) VALUES ($1,$2,1,'$first',1,true)",
        )
        .bind(account)
        .bind(ROOM)
        .execute(store.pool())
        .await
        .unwrap();
        // Two controls in the selected room and one mismatch in another room.
        query(
            "INSERT INTO events (account_id, room_id, event_id, sender, origin_ts, event_type, raw_event, \
                                 utd_reason, utd_reason_detail) \
             SELECT $1, CASE WHEN i = -2 THEN '!other:localhost' ELSE $2 END, '$' || i, \
                '@ghost:localhost', i, 'm.room.encrypted', '{}', \
                CASE WHEN i = -1 THEN 'other' ELSE 'sender_not_trusted' END, \
                CASE WHEN i = 0 THEN 'unsigned_device' WHEN i <> -1 THEN 'mismatched_sender' END \
             FROM generate_series(-2, $3::bigint) i",
        )
        .bind(account).bind(ROOM).bind(count).execute(store.pool()).await.unwrap();
        assert!(store.set_room_bridge(account, ROOM, BOT).await.unwrap());
        account
    }

    async fn next(store: &Store, account: Uuid) -> (BridgeRetry, Vec<PendingUtd>) {
        store.next_bridge_retry(account).await.unwrap().unwrap()
    }

    async fn finish(store: &Store, account: Uuid) {
        let (page, rows) = next(store, account).await;
        assert!(rows.is_empty());
        assert!(store.checkpoint_bridge_retry(page, &[]).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn bridge_retry_resumes_at_the_first_failed_row_after_later_pages() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let store = Store::connect(&url, 3).await.unwrap();
        let account = selection(&store, 129).await;
        let (page, rows) = next(&store, account).await;
        assert_eq!(rows.len(), 128);
        assert_eq!(rows[0].event_id, "$1");
        let attempted: Vec<_> = rows
            .iter()
            .filter(|r| r.event_id != "$127")
            .map(|r| r.id)
            .collect();
        assert!(store
            .checkpoint_bridge_retry(page, &attempted)
            .await
            .unwrap());

        // Reopening the store and repeating the PUT preserve the checkpoint.
        let store = Store::connect(&url, 3).await.unwrap();
        assert!(store.set_room_bridge(account, ROOM, BOT).await.unwrap());
        let (page, rows) = next(&store, account).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].event_id, "$129");
        assert!(store
            .checkpoint_bridge_retry(page, &[rows[0].id])
            .await
            .unwrap());
        finish(&store, account).await;
        assert!(store.next_bridge_retry(account).await.unwrap().is_none());
        query(
            "UPDATE room_bridges SET retry_at=now() WHERE account_id=$1 AND retry_at IS NOT NULL",
        )
        .bind(account)
        .execute(store.pool())
        .await
        .unwrap();
        let (page, rows) = next(&store, account).await;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].event_id, "$127");
        // Subscription reconciliation catches a trust change that never
        // reached PostgreSQL, even on a previously completed selection.
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        store.checkpoint_bridge_retry(page, &ids).await.unwrap();
        finish(&store, account).await;
        assert!(store.next_bridge_retry(account).await.unwrap().is_none());
        store.queue_bridge_retries(account, None).await.unwrap();
        let (_, rows) = next(&store, account).await;
        assert_eq!(rows[0].event_id, "$1");
        store.delete_account_row(account).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn bridge_retry_schedules_every_room_for_a_bot_and_skips_locked_rooms() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
            .await
            .unwrap();
        let account = selection(&store, 0).await;
        finish(&store, account).await;
        query(
            "INSERT INTO room_bridges (account_id, room_id, bridge_user_id, retry_at) \
             SELECT $1, '!r' || i || ':localhost', $2, NULL FROM generate_series(1,128) i",
        )
        .bind(account)
        .bind(BOT)
        .execute(store.pool())
        .await
        .unwrap();
        store
            .queue_bridge_retries(account, Some(&[BOT]))
            .await
            .unwrap();
        let scheduled: i64 = query_scalar(
            "SELECT count(*) FROM room_bridges WHERE account_id=$1 AND retry_at IS NOT NULL",
        )
        .bind(account)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(scheduled, 129);

        let (first, _) = next(&store, account).await;
        let mut lock = store.pool().begin().await.unwrap();
        query("SELECT 1 FROM room_bridges WHERE account_id=$1 AND room_id=$2 FOR UPDATE")
            .bind(account)
            .bind(&first.room_id)
            .execute(&mut *lock)
            .await
            .unwrap();
        let (other, _) = next(&store, account).await;
        assert_ne!(first.room_id, other.room_id);
        lock.rollback().await.unwrap();
        store.delete_account_row(account).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn bridge_retry_scopes_updates_and_fences_stale_checkpoints() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 3)
            .await
            .unwrap();
        let account = selection(&store, 1).await;
        let other = selection(&store, 0).await;
        finish(&store, other).await;
        let (page, rows) = next(&store, account).await;
        assert!(store.clear_room_bridge(account, ROOM).await.unwrap());
        assert!(store.next_bridge_retry(account).await.unwrap().is_none());
        assert!(store.set_room_bridge(account, ROOM, BOT).await.unwrap());
        assert!(!store
            .checkpoint_bridge_retry(page, &[rows[0].id])
            .await
            .unwrap());
        let (page, rows) = next(&store, account).await;
        assert!(store
            .checkpoint_bridge_retry(page, &[rows[0].id])
            .await
            .unwrap());

        // A new mismatch cannot extend the old pass indefinitely.
        query(
            "INSERT INTO events (account_id, room_id, event_id, sender, origin_ts, event_type, raw_event, \
                                 utd_reason, utd_reason_detail) \
             VALUES ($1, $2, '$later', '@ghost:localhost', 2, 'm.room.encrypted', '{}', \
                     'sender_not_trusted', 'mismatched_sender')",
        )
        .bind(account).bind(ROOM).execute(store.pool()).await.unwrap();

        // A notification racing the completion of a pass must survive.
        let (old, empty) = next(&store, account).await;
        assert!(empty.is_empty());
        store
            .queue_bridge_retries(account, Some(&[BOT]))
            .await
            .unwrap();
        assert!(store.checkpoint_bridge_retry(old, &[]).await.unwrap());
        let (cursor,): (i64,) = query_as(
            "SELECT retry_cursor FROM room_bridges WHERE account_id=$1 AND retry_at IS NOT NULL",
        )
        .bind(account)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(cursor, 0);
        assert!(store.next_bridge_retry(other).await.unwrap().is_none());

        store
            .queue_bridge_retries(other, Some(&["@unrelated:localhost"]))
            .await
            .unwrap();
        assert!(store.set_room_bridge(other, ROOM, BOT).await.unwrap());
        assert!(store.next_bridge_retry(other).await.unwrap().is_none());
        store
            .queue_bridge_retries(other, Some(&[BOT]))
            .await
            .unwrap();
        let (stale, _) = next(&store, other).await;
        assert!(store
            .set_room_bridge(other, ROOM, "@new:localhost")
            .await
            .unwrap());
        assert!(!store.checkpoint_bridge_retry(stale, &[]).await.unwrap());
        store
            .set_exclude_insecure_devices(other, false)
            .await
            .unwrap();
        assert!(store.next_bridge_retry(other).await.unwrap().is_none());
        store
            .set_exclude_insecure_devices(other, true)
            .await
            .unwrap();
        finish(&store, other).await;
        store.delete_account_row(other).await.unwrap();
        store.delete_account_row(account).await.unwrap();
    }
}
