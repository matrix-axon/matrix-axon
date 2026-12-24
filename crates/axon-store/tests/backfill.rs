//! DB-gated tests for the M10 backfill cursor and room purge.
//!
//! Require a running Postgres and are `#[ignore]`d by default. Run with:
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store -- --ignored
//! ```

mod common;

use std::time::Duration;

use axon_store::{PageSpeed, RoomBackfillFailure};
use common::{insert_message, migrated_store, raw_pool, test_account};
use sqlx_postgres::PgPool;
use uuid::Uuid;

async fn count(pool: &PgPool, sql: &str, account_id: Uuid, room_id: &str) -> i64 {
    let (n,): (i64,) = sqlx_core::query_as::query_as::<_, (i64,)>(sql)
        .bind(account_id)
        .bind(room_id)
        .fetch_one(pool)
        .await
        .expect("count query");
    n
}

async fn seed_room_state(pool: &PgPool, account_id: Uuid, room_id: &str) {
    sqlx_core::query::query(
        "INSERT INTO room_state \
             (account_id, room_id, event_type, state_key, event_id, sender, origin_ts, content) \
         VALUES ($1, $2, 'm.room.name', '', $3, '@alice:localhost', 1, '{}'::jsonb)",
    )
    .bind(account_id)
    .bind(room_id)
    .bind(format!("$state-{}:localhost", Uuid::new_v4()))
    .execute(pool)
    .await
    .expect("seed room_state");
}

async fn seed_room_account_data(pool: &PgPool, account_id: Uuid, room_id: &str) {
    sqlx_core::query::query(
        "INSERT INTO account_data (account_id, room_id, event_type, content) \
         VALUES ($1, $2, 'm.fully_read', '{}'::jsonb)",
    )
    .bind(account_id)
    .bind(room_id)
    .execute(pool)
    .await
    .expect("seed account_data");
}

/// Record the local user's own membership in a room (upsert the `m.room.member`
/// tuple keyed by their user id), so the membership filter has a leave/ban/join
/// signal to act on.
async fn set_membership(pool: &PgPool, account_id: Uuid, room_id: &str, user_id: &str, m: &str) {
    sqlx_core::query::query(
        "INSERT INTO room_state \
             (account_id, room_id, event_type, state_key, event_id, sender, origin_ts, content) \
         VALUES ($1, $2, 'm.room.member', $3, $4, $3, 1, jsonb_build_object('membership', $5::text)) \
         ON CONFLICT (account_id, room_id, event_type, state_key) DO UPDATE \
             SET content = EXCLUDED.content",
    )
    .bind(account_id)
    .bind(room_id)
    .bind(user_id)
    .bind(format!("$m-{}:localhost", Uuid::new_v4()))
    .bind(m)
    .execute(pool)
    .await
    .expect("set membership");
}

/// No cursor exists until the first page is saved.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_room_backfill_is_none_before_first_write() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let got = store
        .get_room_backfill(account_id, &room_id)
        .await
        .expect("get");
    assert!(got.is_none(), "no row should exist before first save");

    common::cleanup_account(&pool, account_id).await;
}

/// A first save inserts the cursor; a later save updates the token/complete flag
/// and *accumulates* the running event count rather than overwriting it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn save_room_backfill_roundtrips_and_accumulates() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok-1", Some(7))),
            false,
            40,
            PageSpeed::Fast,
        )
        .await
        .expect("first save");
    let first = store
        .get_room_backfill(account_id, &room_id)
        .await
        .expect("get")
        .expect("row exists");
    assert_eq!(first.oldest_seen_token.as_deref(), Some("tok-1"));
    assert_eq!(first.arrival_position, Some(7));
    assert!(!first.complete);
    assert_eq!(first.events_backfilled, 40);

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok-2", None)),
            false,
            35,
            PageSpeed::Fast,
        )
        .await
        .expect("second save");
    let second = store
        .get_room_backfill(account_id, &room_id)
        .await
        .expect("get")
        .expect("row exists");
    assert_eq!(second.oldest_seen_token.as_deref(), Some("tok-2"));
    assert_eq!(second.arrival_position, None, "saved with its own token");
    assert_eq!(
        second.events_backfilled, 75,
        "count accumulates across pages"
    );

    // Exhaustion: end came back NULL -> complete, no further token.
    store
        .save_room_backfill(account_id, &room_id, None, true, 5, PageSpeed::Fast)
        .await
        .expect("final save");
    let done = store
        .get_room_backfill(account_id, &room_id)
        .await
        .expect("get")
        .expect("row exists");
    assert!(done.complete, "room marked complete");
    assert!(done.oldest_seen_token.is_none());
    assert_eq!(done.events_backfilled, 80);

    common::cleanup_account(&pool, account_id).await;
}

fn retryable(retry_after: Duration, parked: bool) -> RoomBackfillFailure<'static> {
    RoomBackfillFailure {
        kind: "retryable",
        retry_after,
        parked,
        clear_token: false,
        timed_out: false,
    }
}

async fn last_failure(pool: &PgPool, account_id: Uuid, room_id: &str) -> Option<String> {
    let (kind,): (Option<String>,) = sqlx_core::query_as::query_as(
        "SELECT last_failure FROM room_backfill WHERE account_id = $1 AND room_id = $2",
    )
    .bind(account_id)
    .bind(room_id)
    .fetch_one(pool)
    .await
    .expect("last_failure");
    kind
}

/// ADR 0121: a retryable failure counts against the room, defers its next
/// attempt and keeps the saved token, so a retry resumes from the same position
/// rather than from the live end.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retryable_failure_defers_the_room_and_keeps_its_token() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-fail").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("deep-token", None)),
            false,
            100,
            PageSpeed::Fast,
        )
        .await
        .expect("save");
    let fresh = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fresh.consecutive_failures, 0);
    assert!(fresh.retry_due && !fresh.parked);

    for expected in 1..=2 {
        store
            .record_room_backfill_failure(
                account_id,
                &room_id,
                retryable(Duration::from_secs(60), false),
            )
            .await
            .expect("record failure");
        let state = store
            .get_room_backfill(account_id, &room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.consecutive_failures, expected);
        assert!(!state.retry_due, "the room waits out its backoff");
        assert!(!state.parked);
        assert_eq!(state.oldest_seen_token.as_deref(), Some("deep-token"));
        assert_eq!(state.events_backfilled, 100, "a failure adds no events");
    }
    assert_eq!(
        last_failure(&pool, account_id, &room_id).await.as_deref(),
        Some("retryable")
    );

    // The list query the sweep uses sees the same state.
    let listed = store.list_room_backfill(account_id).await.expect("list");
    let state = &listed[&room_id];
    assert_eq!(state.consecutive_failures, 2);
    assert!(!state.retry_due);

    common::cleanup_account(&pool, account_id).await;
}

/// A zero delay leaves the room due at once — the rejected-token path, which
/// also drops the token so the next page starts from the live end.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rejected_token_is_cleared_and_the_room_stays_due() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-reject").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("stale-token", None)),
            false,
            10,
            PageSpeed::Fast,
        )
        .await
        .expect("save");
    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            RoomBackfillFailure {
                kind: "rejected",
                retry_after: Duration::ZERO,
                parked: false,
                clear_token: true,
                timed_out: false,
            },
        )
        .await
        .expect("record rejection");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        state.oldest_seen_token.is_none(),
        "the rejected token is dropped"
    );
    assert!(state.retry_due, "a rejection is retried next sweep");
    assert!(!state.complete);
    assert_eq!(state.events_backfilled, 10);
    assert_eq!(state.token_rejections, 1);

    // The walk back down from the live end succeeds. That clears the failure
    // count but not the rejection count, which is what lets a second rejection
    // at the same depth park the room.
    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("walked-back", None)),
            false,
            20,
            PageSpeed::Fast,
        )
        .await
        .expect("save");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(state.token_rejections, 1, "a success keeps the count");

    // A retryable failure clears no token and counts no rejection.
    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            retryable(Duration::from_secs(60), false),
        )
        .await
        .expect("record failure");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.token_rejections, 1);
    assert_eq!(state.oldest_seen_token.as_deref(), Some("walked-back"));

    common::cleanup_account(&pool, account_id).await;
}

/// A room that will not be paged again (it reached a lowered depth cap) has its
/// failure state cleared without a page, so status stops counting it as parked.
/// The rejection count stays, as it does on a successful page.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn clearing_failures_unparks_the_room_and_keeps_its_cursor() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-unpark").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok", None)),
            false,
            300,
            PageSpeed::Fast,
        )
        .await
        .expect("save");
    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            RoomBackfillFailure {
                kind: "rejected",
                retry_after: Duration::from_secs(86_400),
                parked: true,
                clear_token: true,
                timed_out: false,
            },
        )
        .await
        .expect("park");
    store
        .clear_room_backfill_failures(account_id, &room_id)
        .await
        .expect("clear");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!state.parked);
    assert!(state.retry_due);
    assert_eq!(state.consecutive_failures, 0);
    assert_eq!(last_failure(&pool, account_id, &room_id).await, None);
    assert_eq!(state.token_rejections, 1);
    assert_eq!(state.events_backfilled, 300, "the cursor is untouched");
    assert!(!state.complete);

    common::cleanup_account(&pool, account_id).await;
}

/// A room whose very first page fails has no cursor yet; the failure must still
/// be recorded, or the room would be retried every sweep.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_first_page_creates_the_cursor() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-first").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            retryable(Duration::from_secs(60), false),
        )
        .await
        .expect("record failure");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .expect("a row now carries the backoff");
    assert_eq!(state.consecutive_failures, 1);
    assert!(!state.retry_due);
    assert!(state.oldest_seen_token.is_none());
    assert!(!state.complete);
    assert_eq!(state.events_backfilled, 0);

    common::cleanup_account(&pool, account_id).await;
}

/// A successful page clears the count, the class, the delay and the park.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_successful_page_clears_failure_state() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-clear").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            retryable(Duration::from_secs(86_400), true),
        )
        .await
        .expect("park");
    let parked = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert!(parked.parked && !parked.retry_due);

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok", None)),
            false,
            50,
            PageSpeed::Fast,
        )
        .await
        .expect("save after the park expired");
    let state = store
        .get_room_backfill(account_id, &room_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.consecutive_failures, 0);
    assert!(state.retry_due);
    assert!(!state.parked);
    assert_eq!(last_failure(&pool, account_id, &room_id).await, None);
    assert_eq!(state.oldest_seen_token.as_deref(), Some("tok"));

    common::cleanup_account(&pool, account_id).await;
}

/// ADR 0122's amendment of 2026-11-12 (#1037): a timed-out page extends the
/// room's timeout streak. A slow success clears the failure count, backoff and
/// parking but keeps the streak; only a fast page, or clearing the room's
/// failures, resets it. Other failures leave it alone.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_a_fast_page_resets_the_timeout_streak() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf-streak").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let timed_out = RoomBackfillFailure {
        kind: "timed_out",
        retry_after: Duration::from_secs(900),
        parked: false,
        clear_token: false,
        timed_out: true,
    };
    let streak = |store: &axon_store::Store| {
        let store = store.clone();
        let room_id = room_id.clone();
        async move {
            store
                .get_room_backfill(account_id, &room_id)
                .await
                .unwrap()
                .unwrap()
        }
    };

    // A room whose very first page times out gets a row with a streak of 1.
    store
        .record_room_backfill_failure(account_id, &room_id, timed_out)
        .await
        .expect("first timeout");
    assert_eq!(streak(&store).await.timeout_streak, 1);

    // A slow success clears the backoff but keeps the streak.
    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok", None)),
            false,
            100,
            PageSpeed::Slow,
        )
        .await
        .expect("slow page");
    let state = streak(&store).await;
    assert_eq!(state.consecutive_failures, 0);
    assert!(state.retry_due && !state.parked);
    assert_eq!(last_failure(&pool, account_id, &room_id).await, None);
    assert_eq!(state.timeout_streak, 1, "a slow page keeps the streak");

    store
        .record_room_backfill_failure(account_id, &room_id, timed_out)
        .await
        .expect("second timeout");
    let state = streak(&store).await;
    assert_eq!(state.consecutive_failures, 1);
    assert_eq!(state.timeout_streak, 2);
    assert_eq!(
        last_failure(&pool, account_id, &room_id).await.as_deref(),
        Some("timed_out")
    );

    // Another retryable failure counts against the room but not the streak.
    store
        .record_room_backfill_failure(
            account_id,
            &room_id,
            retryable(Duration::from_secs(60), false),
        )
        .await
        .expect("a 5xx");
    let state = streak(&store).await;
    assert_eq!(state.consecutive_failures, 2);
    assert_eq!(state.timeout_streak, 2);

    // The sweep's list query reads the streak too.
    let listed = store.list_room_backfill(account_id).await.expect("list");
    assert_eq!(listed[&room_id].timeout_streak, 2);

    // A fast page resets it.
    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok-2", None)),
            false,
            100,
            PageSpeed::Fast,
        )
        .await
        .expect("fast page");
    assert_eq!(streak(&store).await.timeout_streak, 0);

    // So does clearing the room's failures, for a room backfill stops paging.
    store
        .record_room_backfill_failure(account_id, &room_id, timed_out)
        .await
        .expect("third timeout");
    assert_eq!(streak(&store).await.timeout_streak, 1);
    store
        .clear_room_backfill_failures(account_id, &room_id)
        .await
        .expect("clear");
    let state = streak(&store).await;
    assert_eq!(state.timeout_streak, 0);
    assert_eq!(state.consecutive_failures, 0);

    common::cleanup_account(&pool, account_id).await;
}

/// Deleting the cursor removes the row so a re-join backfills afresh.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn delete_room_backfill_removes_the_cursor() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "bf").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok", None)),
            false,
            10,
            PageSpeed::Fast,
        )
        .await
        .expect("save");
    store
        .delete_room_backfill(account_id, &room_id)
        .await
        .expect("delete");
    assert!(store
        .get_room_backfill(account_id, &room_id)
        .await
        .expect("get")
        .is_none());

    common::cleanup_account(&pool, account_id).await;
}

/// `purge_room` removes every stored trace of the room for the account and
/// appends the room-purge sentinel to the search outbox.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn purge_room_clears_stored_state_and_enqueues_search_purge() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "purge").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    insert_message(&store, account_id, &room_id, 1, "hello world").await;
    insert_message(&store, account_id, &room_id, 2, "second message").await;
    seed_room_state(&pool, account_id, &room_id).await;
    seed_room_account_data(&pool, account_id, &room_id).await;
    store
        .save_room_backfill(
            account_id,
            &room_id,
            Some(("tok", None)),
            false,
            2,
            PageSpeed::Fast,
        )
        .await
        .expect("save backfill");

    store.purge_room(account_id, &room_id).await.expect("purge");

    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE account_id=$1 AND room_id=$2",
            account_id,
            &room_id
        )
        .await,
        0,
        "events removed"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM room_state WHERE account_id=$1 AND room_id=$2",
            account_id,
            &room_id
        )
        .await,
        0,
        "room_state removed"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM account_data WHERE account_id=$1 AND room_id=$2",
            account_id,
            &room_id
        )
        .await,
        0,
        "room account_data removed"
    );
    assert!(
        store
            .get_room_backfill(account_id, &room_id)
            .await
            .expect("get")
            .is_none(),
        "backfill cursor removed"
    );

    // Deleted events carry individual obligations so a later rejoin's documents
    // are never removed by an account/room-wide search sentinel.
    let entries = store.drain_search_outbox(0, 10000).await.unwrap();
    let mine: Vec<_> = entries
        .iter()
        .filter(|entry| entry.account_id == account_id)
        .collect();
    assert_eq!(mine.len(), 4, "two ingestion and two deletion obligations");
    assert!(mine.iter().all(|entry| entry.room_purge().is_none()));

    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM room_summaries WHERE account_id=$1 AND room_id=$2",
            account_id,
            &room_id
        )
        .await,
        0,
        "room_summaries removed"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// `purge_room` is scoped: it never touches another room, nor another account's
/// copy of the same room.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn purge_room_leaves_other_rooms_and_accounts_intact() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_a = test_account(&store, "purge-a").await;
    let account_b = test_account(&store, "purge-b").await;
    let shared_room = format!("!shared-{}:localhost", Uuid::new_v4());
    let other_room = format!("!other-{}:localhost", Uuid::new_v4());

    insert_message(&store, account_a, &shared_room, 1, "a in shared").await;
    insert_message(&store, account_a, &other_room, 1, "a in other").await;
    insert_message(&store, account_b, &shared_room, 1, "b in shared").await;

    store
        .purge_room(account_a, &shared_room)
        .await
        .expect("purge");

    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE account_id=$1 AND room_id=$2",
            account_a,
            &shared_room
        )
        .await,
        0,
        "purged account's copy of the shared room is gone"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE account_id=$1 AND room_id=$2",
            account_a,
            &other_room
        )
        .await,
        1,
        "the account's other room is untouched"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE account_id=$1 AND room_id=$2",
            account_b,
            &shared_room
        )
        .await,
        1,
        "the other account's copy of the shared room is untouched"
    );

    common::cleanup_account(&pool, account_a).await;
    common::cleanup_account(&pool, account_b).await;
}

/// Re-purging an already-purged (now empty) room enqueues no additional search
/// obligation — the guard that keeps the leave state re-observed on later syncs
/// from growing `search_outbox` unboundedly.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn purge_room_rerun_enqueues_no_duplicate_obligation() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "purge-idem").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    insert_message(&store, account_id, &room_id, 1, "hello").await;

    store
        .purge_room(account_id, &room_id)
        .await
        .expect("first purge");
    store
        .purge_room(account_id, &room_id)
        .await
        .expect("second purge (no-op)");

    let entries = store.drain_search_outbox(0, 10000).await.unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.account_id == account_id)
            .count(),
        2,
        "one ingestion and one deletion obligation; rerun adds nothing"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// The membership filter (ADR 0044): `get_event_if_joined` hides events in a room
/// the local user has left, and shows them again after a re-join — while plain
/// `get_event` is unaffected. This is the non-destructive default that keeps
/// left-room content out of search without deleting anything.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_if_joined_reflects_membership() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "member").await;
    let user_id = store
        .get_account(account_id)
        .await
        .expect("get account")
        .expect("account exists")
        .user_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = insert_message(&store, account_id, &room_id, 1, "still here").await;

    // Joined (no membership row yet): both reads see the event.
    assert!(store
        .get_event(account_id, &event_id)
        .await
        .unwrap()
        .is_some());
    assert!(store
        .get_event_if_joined(account_id, &event_id)
        .await
        .unwrap()
        .is_some());

    // Leave: the plain read still returns it; the joined-filtered read hides it.
    set_membership(&pool, account_id, &room_id, &user_id, "leave").await;
    assert!(
        store
            .get_event(account_id, &event_id)
            .await
            .unwrap()
            .is_some(),
        "unfiltered read is unaffected by membership"
    );
    assert!(
        store
            .get_event_if_joined(account_id, &event_id)
            .await
            .unwrap()
            .is_none(),
        "left-room event is hidden from the membership-filtered read"
    );

    // Re-join: it reappears (reversible, nothing was deleted).
    set_membership(&pool, account_id, &room_id, &user_id, "join").await;
    assert!(
        store
            .get_event_if_joined(account_id, &event_id)
            .await
            .unwrap()
            .is_some(),
        "re-joining restores the event to search"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Re-upserting the same event is a no-op that appends no duplicate search-outbox
/// obligation — the property the backfill engine relies on for idempotent re-runs.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn reingesting_an_event_appends_no_duplicate_outbox_row() {
    use axon_store::NewEvent;

    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "idem").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = format!("$evt-{}:localhost", Uuid::new_v4());
    let content = serde_json::json!({ "msgtype": "m.text", "body": "once" });
    let ev = NewEvent {
        event_id: &event_id,
        room_id: &room_id,
        account_id,
        sender: "@alice:localhost",
        origin_ts: 1,
        event_type: "m.room.message",
        content: Some(content.clone()),
        raw_event: serde_json::json!({ "type": "m.room.message", "content": content }),
        megolm_session_id: None,
        redacts: None,
        relates_to: None,
        decrypted_body_text: Some("once"),
    };

    store.upsert_event(&ev).await.expect("first upsert");
    store
        .upsert_event(&ev)
        .await
        .expect("second upsert (no-op)");

    let events = count(
        &pool,
        "SELECT count(*) FROM events WHERE account_id=$1 AND room_id=$2",
        account_id,
        &room_id,
    )
    .await;
    assert_eq!(events, 1, "one events row despite two upserts");

    let (outbox,): (i64,) = sqlx_core::query_as::query_as::<_, (i64,)>(
        "SELECT count(*) FROM search_outbox WHERE account_id=$1 AND event_id=$2",
    )
    .bind(account_id)
    .bind(&event_id)
    .fetch_one(&pool)
    .await
    .expect("outbox count");
    assert_eq!(
        outbox, 1,
        "second (conflicting) upsert appends no outbox row"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// `list_room_backfill` returns every room's cursor for the account in one call —
/// the per-sweep batch read the backfill task uses instead of a per-room lookup.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn list_room_backfill_returns_all_cursors() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "list").await;
    let room_a = format!("!a-{}:localhost", Uuid::new_v4());
    let room_b = format!("!b-{}:localhost", Uuid::new_v4());

    store
        .save_room_backfill(
            account_id,
            &room_a,
            Some(("tok-a", None)),
            false,
            10,
            PageSpeed::Fast,
        )
        .await
        .expect("save a");
    store
        .save_room_backfill(account_id, &room_b, None, true, 20, PageSpeed::Fast)
        .await
        .expect("save b");

    let map = store.list_room_backfill(account_id).await.expect("list");
    assert_eq!(map.len(), 2);
    assert_eq!(map[&room_a].oldest_seen_token.as_deref(), Some("tok-a"));
    assert!(!map[&room_a].complete);
    assert!(map[&room_b].complete);
    assert_eq!(map[&room_b].events_backfilled, 20);

    common::cleanup_account(&pool, account_id).await;
}

/// `backfill_progress` counts the account's events and its joined rooms, and how
/// many are fully backfilled — excluding left rooms (the `GET /v1/status` feed).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_progress_counts_joined_rooms_and_completion() {
    let store = migrated_store().await;
    let pool = raw_pool().await;
    let account_id = test_account(&store, "progress").await;
    let user_id = store
        .get_account(account_id)
        .await
        .expect("get account")
        .expect("account exists")
        .user_id;
    let room_a = format!("!a-{}:localhost", Uuid::new_v4());
    let room_b = format!("!b-{}:localhost", Uuid::new_v4());
    let room_left = format!("!left-{}:localhost", Uuid::new_v4());
    let room_banned = format!("!banned-{}:localhost", Uuid::new_v4());
    let room_empty = format!("!empty-{}:localhost", Uuid::new_v4());

    insert_message(&store, account_id, &room_a, 1, "a1").await;
    insert_message(&store, account_id, &room_a, 2, "a2").await;
    insert_message(&store, account_id, &room_b, 1, "b1").await;
    insert_message(&store, account_id, &room_left, 1, "gone").await;
    insert_message(&store, account_id, &room_banned, 1, "banned").await;
    // A summary without events must not count as a room with stored history.
    insert_message(&store, account_id, &room_empty, 1, "removed").await;
    sqlx_core::query::query("DELETE FROM events WHERE account_id = $1 AND room_id = $2")
        .bind(account_id)
        .bind(&room_empty)
        .execute(&pool)
        .await
        .expect("remove empty room event");
    // Room A fully backfilled; B still ongoing (no row); left/banned rooms excluded.
    store
        .save_room_backfill(account_id, &room_a, None, true, 2, PageSpeed::Fast)
        .await
        .expect("complete a");
    set_membership(&pool, account_id, &room_left, &user_id, "leave").await;
    set_membership(&pool, account_id, &room_banned, &user_id, "ban").await;
    store
        .save_room_backfill(account_id, &room_banned, None, true, 1, PageSpeed::Fast)
        .await
        .expect("complete banned room");
    let empty_account = test_account(&store, "empty-progress").await;

    let progress = store.backfill_progress().await.expect("progress");
    assert!(progress.iter().all(|p| p.account_id != empty_account));
    let row = progress
        .into_iter()
        .find(|p| p.account_id == account_id)
        .expect("account present");
    assert_eq!(row.events_total, 5, "all events counted, incl. left/ban");
    assert_eq!(row.rooms_total, 2, "left, banned, and empty rooms excluded");
    assert_eq!(row.rooms_backfilled, 1, "only room A is complete");
    assert_eq!(row.rooms_parked, 0, "nothing parked yet");

    // Parking room B shows up in status; a parked room that later completed would
    // count as backfilled, not parked.
    store
        .record_room_backfill_failure(
            account_id,
            &room_b,
            RoomBackfillFailure {
                kind: "retryable",
                retry_after: Duration::from_secs(86_400),
                parked: true,
                clear_token: false,
                timed_out: false,
            },
        )
        .await
        .expect("park b");
    let progress = store.backfill_progress().await.expect("progress");
    let row = progress
        .into_iter()
        .find(|p| p.account_id == account_id)
        .expect("account present");
    assert_eq!(row.rooms_parked, 1, "room B is parked");
    assert_eq!(row.rooms_backfilled, 1, "a parked room is not complete");

    common::cleanup_account(&pool, empty_account).await;
    common::cleanup_account(&pool, account_id).await;
}

/// PostgreSQL must cancel a blocked status query even after its Rust future is
/// dropped, and the single-connection pool must be usable with its original
/// statement timeout after either a query error or caller cancellation.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn backfill_progress_timeout_releases_connection_even_after_caller_cancels() {
    use std::time::{Duration, Instant};

    let store = axon_store::Store::connect_with_config(&axon_core::DatabaseConfig {
        url: std::env::var("DATABASE_URL").expect("DATABASE_URL"),
        max_connections: 1,
        timeouts: axon_core::DatabaseTimeouts {
            statement_secs: 1,
            lock_secs: 2,
            ..Default::default()
        },
    })
    .await
    .expect("single-connection store");
    let pool = raw_pool().await;
    let (original_timeout,): (String,) =
        sqlx_core::query_as::query_as("SELECT current_setting('statement_timeout')")
            .fetch_one(store.status_pool())
            .await
            .expect("original settings");

    for cancel_caller in [false, true] {
        let (pid,): (i32,) = sqlx_core::query_as::query_as("SELECT pg_backend_pid()")
            .fetch_one(store.status_pool())
            .await
            .expect("query backend");
        let mut blocker = pool.begin().await.expect("blocker transaction");
        sqlx_core::query::query("LOCK TABLE room_summaries IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await
            .expect("block status query");
        let started = Instant::now();
        let caller_store = store.clone();
        let caller = tokio::spawn(async move { caller_store.backfill_progress().await });

        // Observe the real statement waiting in PostgreSQL before canceling.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (waiting,): (bool,) = sqlx_core::query_as::query_as(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE pid = $1 AND state = 'active' AND wait_event_type = 'Lock')",
                )
                .bind(pid)
                .fetch_one(&pool)
                .await
                .expect("observe blocked query");
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("query reached PostgreSQL");

        if cancel_caller {
            caller.abort();
            assert!(caller.await.expect_err("caller canceled").is_cancelled());
        } else {
            let error = tokio::time::timeout(Duration::from_secs(7), caller)
                .await
                .expect("database statement bounded")
                .expect("caller finished")
                .expect_err("locked query timed out");
            assert_eq!(error.diagnostic_reason(), "database_query_canceled");
        }

        // SQLx may discard a connection when the caller is canceled. Check
        // PostgreSQL itself so a replacement connection cannot hide an orphaned
        // statement still running on the original backend.
        tokio::time::timeout(Duration::from_secs(7), async {
            loop {
                let (active,): (bool,) = sqlx_core::query_as::query_as(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                     WHERE pid = $1 AND state = 'active')",
                )
                .bind(pid)
                .fetch_one(&pool)
                .await
                .expect("observe original backend");
                if !active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("original PostgreSQL statement stopped");

        // Keep the table locked while verifying pool recovery and deadlines
        // on either the reused connection or its replacement.
        let (reused_pid, timeout): (i32, String) =
            tokio::time::timeout(Duration::from_secs(7), async {
                sqlx_core::query_as::query_as(
                    "SELECT pg_backend_pid(), current_setting('statement_timeout')",
                )
                .fetch_one(store.status_pool())
                .await
            })
            .await
            .expect("pool connection released")
            .expect("connection usable after rollback");
        if !cancel_caller {
            assert_eq!(reused_pid, pid);
        }
        assert_eq!(timeout, original_timeout);
        assert!(started.elapsed() < Duration::from_secs(4));
        blocker.rollback().await.expect("release table lock");
    }

    store.backfill_progress().await.expect("status recovers");
    let (timeout,): (String,) = sqlx_core::query_as::query_as("SHOW statement_timeout")
        .fetch_one(store.status_pool())
        .await
        .expect("settings after successful query");
    assert_eq!(timeout, original_timeout);
}
