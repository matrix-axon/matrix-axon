//! PostgreSQL availability regression tests. Run against a disposable database:
//! DATABASE_URL=... cargo test -p axon-store --test database_timeouts -- --ignored --test-threads=1

mod common;

use std::time::{Duration, Instant};

use axon_core::{DatabaseConfig, DatabaseTimeouts};
use axon_store::{PageSpeed, Store};
use common::{cleanup_account, insert_message, raw_pool, test_account, TriggerFixture};
use sqlx_postgres::PgPool;
use uuid::Uuid;

async fn bounded_store(timeouts: DatabaseTimeouts) -> Store {
    Store::connect_with_config(&DatabaseConfig {
        url: std::env::var("DATABASE_URL").expect("DATABASE_URL"),
        max_connections: 1,
        timeouts,
    })
    .await
    .expect("bounded store")
}

async fn settings(pool: &PgPool) -> (i32, i32, i32) {
    sqlx_core::query_as::query_as(
        "SELECT \
         (SELECT setting::int FROM pg_settings WHERE name = 'statement_timeout'), \
         (SELECT setting::int FROM pg_settings WHERE name = 'lock_timeout'), \
         (SELECT setting::int FROM pg_settings WHERE name = 'idle_in_transaction_session_timeout')",
    )
    .fetch_one(pool)
    .await
    .expect("PostgreSQL deadlines")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_statements_and_connection_replacements_inherit_deadlines() {
    let store = bounded_store(DatabaseTimeouts {
        statement_secs: 1,
        lock_secs: 2,
        idle_transaction_secs: 3,
        ..Default::default()
    })
    .await;
    assert_eq!(settings(store.pool()).await, (1000, 2000, 3000));
    let error = tokio::time::timeout(Duration::from_secs(3), async {
        sqlx_core::query::query("SELECT pg_sleep(10)")
            .execute(store.pool())
            .await
    })
    .await
    .expect("server-side statement deadline")
    .expect_err("query canceled by PostgreSQL");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
    assert_eq!(settings(store.pool()).await, (1000, 2000, 3000));
    store.pool().acquire().await.unwrap().close().await.unwrap();
    assert_eq!(settings(store.pool()).await, (1000, 2000, 3000));
}

async fn jit(pool: &PgPool) -> String {
    sqlx_core::query_scalar::query_scalar("SELECT current_setting('jit')")
        .fetch_one(pool)
        .await
        .expect("jit setting")
}

/// JIT compiled the media lookup for about 2.4 s on a large store, a statement
/// that runs in about 50 ms (#1294), so no Axon pool may leave it on.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn every_pool_and_connection_replacement_turns_jit_off() {
    // Ask for `jit = on` at connection startup. That outranks postgresql.conf,
    // ALTER DATABASE and ALTER ROLE, so the test means the same thing whatever
    // the server's own setting is.
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}options[jit]=on");
    // Control: a connection without Axon's session setup really has JIT on.
    let raw = PgPool::connect(&url).await.expect("raw pool connect");
    assert_eq!(
        jit(&raw).await,
        "on",
        "startup option jit=on was not applied"
    );
    raw.close().await;

    let config = DatabaseConfig {
        url,
        max_connections: 1,
        timeouts: DatabaseTimeouts::default(),
    };
    let store = Store::connect_with_config(&config)
        .await
        .expect("bounded store");
    let migration = Store::migration_pool(&config).expect("migration pool");
    for pool in store.pools().into_iter().chain([&migration]) {
        assert_eq!(jit(pool).await, "off");
    }
    for pool in store.pools() {
        pool.acquire().await.unwrap().close().await.unwrap();
        assert_eq!(jit(pool).await, "off");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn pool_waits_and_bootstrap_lock_waits_are_bounded() {
    let store = bounded_store(DatabaseTimeouts {
        statement_secs: 3,
        lock_secs: 1,
        acquire_secs: 1,
        ..Default::default()
    })
    .await;
    let held = store.pool().acquire().await.expect("take only connection");
    let started = Instant::now();
    let error = store.list_accounts().await.expect_err("pool unavailable");
    assert_eq!(error.diagnostic_reason(), "pool_timeout");
    assert!(started.elapsed() < Duration::from_secs(3));
    drop(held);

    // The real advisory lock used by web bootstrap, held by another session.
    let pool = raw_pool().await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx_core::query::query("SELECT pg_advisory_xact_lock($1)")
        .bind(0x4158_4f4e_424f_4f54_i64)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let started = Instant::now();
    let error = store
        .issue_first_bootstrap_token("deadline regression")
        .await
        .expect_err("bootstrap lock held");
    assert_eq!(error.diagnostic_reason(), "database_lock_timeout");
    assert!(started.elapsed() < Duration::from_secs(3));
    store
        .list_accounts()
        .await
        .expect("ordinary pool recovered");
    blocker.rollback().await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bulk_jobs_use_one_separate_connection_and_a_longer_deadline() {
    let store = bounded_store(DatabaseTimeouts {
        statement_secs: 1,
        lock_secs: 4,
        acquire_secs: 1,
        maintenance_statement_secs: 3,
        ..Default::default()
    })
    .await;
    let pool = raw_pool().await;
    let account = test_account(&store, "bulk-deadline").await;
    let room = format!("!bulk-{}:localhost", Uuid::new_v4());
    let event_id = insert_message(&store, account, &room, 1, "fixture").await;
    store
        .save_room_backfill(
            account,
            &room,
            Some(("original", None)),
            true,
            1,
            PageSpeed::Fast,
        )
        .await
        .unwrap();
    let token = store
        .issue_token("bulk responsiveness fixture")
        .await
        .unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx_core::query::query("LOCK TABLE events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let bulk_store = store.clone();
    let bulk_room = room.clone();
    let started = Instant::now();
    let bulk = tokio::spawn(async move { bulk_store.purge_room(account, &bulk_room).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (waiting,): (bool,) = sqlx_core::query_as::query_as(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE application_name = 'axon-maintenance' AND state = 'active' \
                   AND wait_event_type = 'Lock')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("bulk query reached its own backend");

    tokio::time::timeout(Duration::from_millis(500), async {
        store.list_accounts().await.unwrap();
        assert!(store.verify_token(&token.token).await.unwrap().is_some());
    })
    .await
    .expect("auth and ordinary reads stay responsive during bulk work");
    let second = store
        .purge_room(account, &room)
        .await
        .expect_err("single bulk connection occupied");
    assert_eq!(second.diagnostic_reason(), "pool_timeout");
    let error = tokio::time::timeout(Duration::from_secs(5), bulk)
        .await
        .unwrap()
        .unwrap()
        .expect_err("bulk statement bounded");
    assert_eq!(error.diagnostic_reason(), "database_query_canceled");
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_secs(5));
    blocker.rollback().await.unwrap();
    // Timeout rolled the atomic purge back, and the maintenance pool recovers.
    assert!(store.get_event(account, &event_id).await.unwrap().is_some());
    assert!(
        store
            .get_room_backfill(account, &room)
            .await
            .unwrap()
            .unwrap()
            .complete,
        "failed deletion must not reset the cursor"
    );
    store.purge_room(account, &room).await.expect("retry purge");
    assert!(store
        .get_room_backfill(account, &room)
        .await
        .unwrap()
        .is_none());
    store.revoke_token(token.id).await.unwrap();
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn abandoned_idle_transactions_release_their_locks() {
    let store = bounded_store(DatabaseTimeouts {
        idle_transaction_secs: 1,
        ..Default::default()
    })
    .await;
    let mut tx = store.pool().begin().await.unwrap();
    sqlx_core::query::query("SELECT 1")
        .execute(&mut *tx)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(sqlx_core::query::query("SELECT 1")
        .execute(&mut *tx)
        .await
        .is_err());
    drop(tx);
    store
        .list_accounts()
        .await
        .expect("terminated backend replaced");
    assert_eq!(settings(store.pool()).await.2, 1000);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn outbox_pruning_spans_batches_and_preserves_unprocessed_rows() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = Uuid::new_v4();
    sqlx_core::query::query(
        "INSERT INTO search_outbox (account_id, event_id) SELECT $1, 'fixture-' || n \
         FROM generate_series(1, 2505) n",
    )
    .bind(account)
    .execute(&pool)
    .await
    .unwrap();
    let (through,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT seq FROM search_outbox WHERE account_id = $1 ORDER BY seq OFFSET 2499 LIMIT 1",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    store.prune_search_outbox(through).await.unwrap();
    let (remaining,): (i64,) =
        sqlx_core::query_as::query_as("SELECT count(*) FROM search_outbox WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 5);
    store.prune_search_outbox(through).await.unwrap();
    sqlx_core::query::query("DELETE FROM search_outbox WHERE account_id = $1")
        .bind(account)
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_slow_status_reads_cannot_exhaust_auth_and_sync_connections() {
    let store = bounded_store(DatabaseTimeouts {
        statement_secs: 3,
        lock_secs: 4,
        acquire_secs: 1,
        ..Default::default()
    })
    .await;
    let pool = raw_pool().await;
    let token = store.issue_token("read isolation fixture").await.unwrap();
    let account = test_account(&store, "status-hot-read").await;
    let event = insert_message(&store, account, "!status-hot:localhost", 1, "message").await;
    let (read_pid,): (i32,) = sqlx_core::query_as::query_as("SELECT pg_backend_pid()")
        .fetch_one(store.status_pool())
        .await
        .unwrap();
    let mut blocker = pool.begin().await.unwrap();
    sqlx_core::query::query("LOCK TABLE room_summaries IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let first_store = store.clone();
    let first = tokio::spawn(async move { first_store.backfill_progress().await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let (waiting,): (bool,) = sqlx_core::query_as::query_as(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 \
                 AND state = 'active' AND wait_event_type = 'Lock')",
            )
            .bind(read_pid)
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("status query running on read backend");
    let mut others = Vec::new();
    for _ in 0..4 {
        let caller = store.clone();
        others.push(tokio::spawn(
            async move { caller.backfill_progress().await },
        ));
    }
    tokio::time::timeout(Duration::from_millis(500), async {
        assert!(store.verify_token(&token.token).await.unwrap().is_some());
        store.list_accounts().await.unwrap();
    })
    .await
    .expect("ordinary pool remains responsive");
    tokio::time::timeout(Duration::from_millis(500), store.get_event(account, &event))
        .await
        .expect("hot message reads do not share the status slot")
        .unwrap();
    for caller in others {
        assert_eq!(
            caller.await.unwrap().unwrap_err().diagnostic_reason(),
            "pool_timeout"
        );
    }
    assert_eq!(
        first.await.unwrap().unwrap_err().diagnostic_reason(),
        "database_query_canceled"
    );
    blocker.rollback().await.unwrap();
    store
        .backfill_progress()
        .await
        .expect("read pool recovered");
    store.revoke_token(token.id).await.unwrap();
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn migration_locks_use_the_longer_budget() {
    let config = DatabaseConfig {
        url: std::env::var("DATABASE_URL").unwrap(),
        max_connections: 1,
        timeouts: DatabaseTimeouts {
            statement_secs: 1,
            lock_secs: 1,
            maintenance_statement_secs: 2,
            migration_statement_secs: 4,
            ..Default::default()
        },
    };
    let migration = Store::migration_pool(&config).unwrap();
    assert_eq!(settings(&migration).await.0, 4000);
    assert_eq!(settings(&migration).await.1, 4000);
    let pool = raw_pool().await;
    let mut blocker = pool.begin().await.unwrap();
    sqlx_core::query::query("SELECT pg_advisory_xact_lock(614614)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let waiting_pool = migration.clone();
    let waiting = tokio::spawn(async move {
        sqlx_core::query::query("SELECT pg_advisory_xact_lock(614614)")
            .execute(&waiting_pool)
            .await
    });
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !waiting.is_finished(),
        "runtime lock budget must not cancel migrations"
    );
    blocker.rollback().await.unwrap();
    waiting.await.unwrap().unwrap();
    migration.close().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_purge_commits_batches_and_retries_durable_intent() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "batch-resume").await;
    let room = "!batch-resume:localhost";
    sqlx_core::query::query(
        "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event) \
         SELECT $1, '$batch-' || n, $2, '@sender:localhost', n, 'm.room.message', '{}'::jsonb \
         FROM generate_series(1, 2505) n")
        .bind(account).bind(room).execute(&pool).await.unwrap();
    let (total,): (i64,) =
        sqlx_core::query_as::query_as("SELECT events_total FROM accounts WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(total, 2505);
    // Fail exactly the second deletion statement. Its rollback must not undo
    // the first committed batch or its corresponding search obligation.
    let function = format!("fail_batch_{}", account.simple());
    let mut fixture = TriggerFixture::new(&function);
    sqlx_core::query::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF OLD.account_id = '{account}'::uuid AND \
            (SELECT events_total FROM accounts WHERE account_id = OLD.account_id) < 2505 \
         THEN RAISE EXCEPTION 'second batch fixture'; END IF; RETURN OLD; END $$"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(&format!("CREATE TRIGGER {function} BEFORE DELETE ON events FOR EACH ROW EXECUTE FUNCTION {function}()"))
        .execute(&pool).await.unwrap();
    assert!(store.purge_room(account, room).await.is_err());
    let (remaining,): (i64,) =
        sqlx_core::query_as::query_as("SELECT events_total FROM accounts WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 1505);
    let (pending,): (bool,) = sqlx_core::query_as::query_as(
        "SELECT EXISTS (SELECT 1 FROM room_purge_intents WHERE account_id = $1)",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(pending);
    let (obligations,): (i64,) =
        sqlx_core::query_as::query_as("SELECT count(*) FROM search_outbox WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(obligations, 1000);
    fixture.remove(&pool).await;
    let fresh = insert_message(&store, account, room, 9999, "after leave / rejoin").await;
    store.retry_room_purges().await.unwrap();
    assert!(
        store.get_event(account, &fresh).await.unwrap().is_some(),
        "retry must preserve events received after the original purge watermark"
    );
    let (remaining,): (i64,) =
        sqlx_core::query_as::query_as("SELECT events_total FROM accounts WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(remaining, 1);
    let (pending,): (bool,) = sqlx_core::query_as::query_as(
        "SELECT EXISTS (SELECT 1 FROM room_purge_intents WHERE account_id = $1)",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!pending);
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn requeued_room_purge_advances_pending_watermark() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "leave-rejoin-leave").await;
    let room = "!repeated-leave:localhost";
    let (user,): (String,) =
        sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut removed = Vec::new();
    let mut previous = 0;
    for stint in 1..=2 {
        for (offset, membership) in [(0, "join"), (1, "leave")] {
            store
                .upsert_room_state_for_local_user(
                    &axon_store::RoomStateUpsert {
                        account_id: account,
                        room_id: room,
                        event_type: "m.room.member",
                        state_key: &user,
                        event_id: &format!("$member-{stint}-{offset}"),
                        sender: &user,
                        origin_ts: stint * 10 + offset,
                        content: Some(serde_json::json!({"membership": membership})),
                    },
                    Some(&user),
                )
                .await
                .unwrap();
            if membership == "join" {
                removed.push(insert_message(&store, account, room, stint, "this stint").await);
            }
        }
        let through = store.queue_room_purge(account, room).await.unwrap();
        assert!(
            through > previous,
            "a new leave must capture the later stint"
        );
        previous = through;
    }
    tokio::time::timeout(Duration::from_millis(100), store.room_purge_notified())
        .await
        .expect("queueing wakes the worker without waiting for its ticker");
    store.retry_room_purges().await.unwrap();
    for event in removed {
        assert!(store.get_event(account, &event).await.unwrap().is_none());
        let (queued,): (bool,) = sqlx_core::query_as::query_as(
            "SELECT EXISTS (SELECT 1 FROM search_outbox WHERE account_id = $1 \
             AND event_id = $2)",
        )
        .bind(account)
        .bind(&event)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(queued, "each stint must have a durable search removal");
    }
    let (pending,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT count(*) FROM room_purge_intents WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn purge_completion_retains_an_intent_advanced_during_cleanup() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "advance-during-purge").await;
    let room = "!advance:localhost";
    insert_message(&store, account, room, 1, "first stint").await;
    store.queue_room_purge(account, room).await.unwrap();
    let fresh = insert_message(&store, account, room, 2, "second stint").await;
    let (fresh_id,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT id FROM events WHERE account_id = $1 AND event_id = $2",
    )
    .bind(account)
    .bind(&fresh)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Deterministically advance the intent after cleanup captured its watermark,
    // just as a second leave could do before the first cleanup finishes.
    let function = format!("advance_intent_{}", account.simple());
    let mut fixture = TriggerFixture::new(&function);
    sqlx_core::query::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         UPDATE room_purge_intents SET through_event_id = {fresh_id} \
         WHERE account_id = '{account}'::uuid; RETURN NULL; END $$"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(&format!(
        "CREATE TRIGGER {function} AFTER DELETE ON events FOR EACH STATEMENT EXECUTE FUNCTION {function}()"))
        .execute(&pool).await.unwrap();
    store.purge_room(account, room).await.unwrap();
    let (pending,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT through_event_id FROM room_purge_intents WHERE account_id = $1 AND room_id = $2",
    )
    .bind(account)
    .bind(room)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        pending, fresh_id,
        "old completion must not erase the new obligation"
    );
    assert!(store.get_event(account, &fresh).await.unwrap().is_some());
    fixture.remove(&pool).await;
    store.retry_room_purges().await.unwrap();
    assert!(store.get_event(account, &fresh).await.unwrap().is_none());
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn leave_state_and_purge_intent_commit_together() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "atomic-leave").await;
    let room = "!atomic-leave:localhost";
    let (user,): (String,) =
        sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap();
    let join = axon_store::RoomStateUpsert {
        account_id: account,
        room_id: room,
        event_type: "m.room.member",
        state_key: &user,
        event_id: "$join",
        sender: &user,
        origin_ts: 10,
        content: Some(serde_json::json!({"membership": "join"})),
    };
    store
        .upsert_room_state_with_purge(&join, Some(&user), true)
        .await
        .unwrap();
    store
        .save_room_backfill(
            account,
            room,
            Some(("complete-token", None)),
            true,
            7,
            PageSpeed::Fast,
        )
        .await
        .unwrap();
    let old = insert_message(&store, account, room, 10, "before leave").await;
    let leave = axon_store::RoomStateUpsert {
        event_id: "$leave",
        origin_ts: 20,
        content: Some(serde_json::json!({"membership": "leave"})),
        account_id: account,
        room_id: room,
        event_type: "m.room.member",
        state_key: &user,
        sender: &user,
    };
    let function = format!("fail_enqueue_{}", account.simple());
    let mut fixture = TriggerFixture::new(&function);
    sqlx_core::query::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF NEW.account_id = '{account}'::uuid THEN RAISE EXCEPTION 'enqueue fixture'; END IF; RETURN NEW; END $$"))
        .execute(&pool).await.unwrap();
    sqlx_core::query::query(&format!(
        "CREATE TRIGGER {function} BEFORE INSERT ON room_purge_intents FOR EACH ROW EXECUTE FUNCTION {function}()"))
        .execute(&pool).await.unwrap();
    assert!(store
        .upsert_room_state_with_redaction_and_purge(
            &leave,
            Some(&user),
            axon_store::RoomStateRedaction::Redacted {
                event_id: Some("$redaction")
            },
            true,
        )
        .await
        .is_err());
    let persisted = store
        .room_state(account, room, "m.room.member", &user)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.content.unwrap()["membership"],
        "join",
        "enqueue failure rolls back membership"
    );
    assert_eq!(
        persisted.redacted, None,
        "enqueue failure rolls back evidence"
    );
    fixture.remove(&pool).await;
    store
        .upsert_room_state_with_redaction_and_purge(
            &leave,
            Some(&user),
            axon_store::RoomStateRedaction::Redacted {
                event_id: Some("$redaction"),
            },
            true,
        )
        .await
        .unwrap();
    let persisted = store
        .room_state(account, room, "m.room.member", &user)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.redacted, Some(true));
    assert_eq!(persisted.redaction_event_id.as_deref(), Some("$redaction"));
    let (through,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT through_event_id FROM room_purge_intents WHERE account_id = $1 AND room_id = $2",
    )
    .bind(account)
    .bind(room)
    .fetch_one(&pool)
    .await
    .unwrap();
    let fresh = insert_message(&store, account, room, 30, "after rejoin").await;
    let rejoin = axon_store::RoomStateUpsert {
        event_id: "$rejoin",
        origin_ts: 30,
        ..join
    };
    store
        .upsert_room_state_with_purge(&rejoin, Some(&user), true)
        .await
        .unwrap();
    // An out-of-order replay must not capture the new stint's events.
    store
        .upsert_room_state_with_purge(&leave, Some(&user), true)
        .await
        .unwrap();
    let (still_through,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT through_event_id FROM room_purge_intents WHERE account_id = $1 AND room_id = $2",
    )
    .bind(account)
    .bind(room)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(still_through, through);
    store.retry_room_purges().await.unwrap();
    assert!(store.get_event(account, &old).await.unwrap().is_none());
    assert!(store.get_event(account, &fresh).await.unwrap().is_some());
    assert!(
        store
            .get_room_backfill(account, room)
            .await
            .unwrap()
            .is_none(),
        "a rejoined room must backfill again after its previous history is purged"
    );
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn failed_purge_page_does_not_starve_later_rooms() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "purge-fairness").await;
    for n in 0..101 {
        store
            .queue_room_purge(account, &format!("!fair-{n:03}:localhost"))
            .await
            .unwrap();
    }
    let function = format!("fail_intent_{}", account.simple());
    let mut fixture = TriggerFixture::new(&function);
    sqlx_core::query::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF OLD.account_id = '{account}'::uuid AND OLD.room_id <> '!fair-100:localhost' \
         THEN RAISE EXCEPTION 'persistent purge failure fixture'; END IF; RETURN OLD; END $$"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(&format!(
        "CREATE TRIGGER {function} BEFORE DELETE ON room_purge_intents FOR EACH ROW EXECUTE FUNCTION {function}()"))
        .execute(&pool).await.unwrap();
    store.retry_room_purges().await.unwrap();
    let (remaining,): (i64,) = sqlx_core::query_as::query_as(
        "SELECT count(*) FROM room_purge_intents WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 101, "the first page keeps its failed intents");
    store.clone().retry_room_purges().await.unwrap();
    let (last_pending,): (bool,) = sqlx_core::query_as::query_as(
        "SELECT EXISTS (SELECT 1 FROM room_purge_intents WHERE account_id = $1 \
         AND room_id = '!fair-100:localhost')",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !last_pending,
        "the next page reaches the later room despite failures"
    );
    fixture.remove(&pool).await;
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_event_writers_release_account_counter_locks() {
    let store = bounded_store(DatabaseTimeouts {
        lock_secs: 1,
        ..Default::default()
    })
    .await;
    let account = test_account(&store, "counter-writers").await;
    let mut writers = tokio::task::JoinSet::new();
    for writer in 0..8 {
        let store = store.clone();
        writers.spawn(async move {
            for event in 0..20 {
                insert_message(
                    &store,
                    account,
                    "!counter:localhost",
                    writer * 20 + event,
                    "concurrent",
                )
                .await;
                // A slow producer must not retain a transaction/account lock
                // between messages; each upsert is one committed SQL statement.
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
    }
    while let Some(result) = writers.join_next().await {
        result.unwrap();
    }
    let pool = raw_pool().await;
    let (maintained, exact): (i64, i64) = sqlx_core::query_as::query_as(
        "SELECT events_total, (SELECT count(*) FROM events WHERE account_id = $1) \
         FROM accounts WHERE account_id = $1",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((maintained, exact), (160, 160));
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires disposable Postgres with CREATEROLE"]
async fn startup_rejects_insufficient_connection_capacity_and_closes_pools() {
    use sqlx_core::connection::ConnectOptions;
    use sqlx_postgres::PgConnectOptions;
    let pool = raw_pool().await;
    let (owner,): (String,) = sqlx_core::query_as::query_as("SELECT current_user")
        .fetch_one(&pool)
        .await
        .unwrap();
    let role = format!("deadline_slots_{}", Uuid::new_v4().simple());
    sqlx_core::query::query(&format!(
        "CREATE ROLE {role} LOGIN PASSWORD 'fixture' CONNECTION LIMIT 4"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(&format!(
        "GRANT \"{}\" TO {role}",
        owner.replace('"', "\"\"")
    ))
    .execute(&pool)
    .await
    .unwrap();
    let url = std::env::var("DATABASE_URL")
        .unwrap()
        .parse::<PgConnectOptions>()
        .unwrap()
        .username(&role)
        .password("fixture")
        .to_url_lossy()
        .to_string();
    let cli_config = DatabaseConfig {
        url: url.clone(),
        max_connections: 5,
        timeouts: DatabaseTimeouts {
            acquire_secs: 1,
            ..Default::default()
        },
    };
    let cli = Store::connect_for_cli(&cli_config)
        .await
        .expect("CLI needs one slot");
    let (cli_slots,): (i64,) =
        sqlx_core::query_as::query_as("SELECT count(*) FROM pg_stat_activity WHERE usename = $1")
            .bind(&role)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        cli_slots, 1,
        "CLI must not reserve the server's full budget"
    );
    cli.pool().close().await;
    drop(cli);
    let result = Store::connect_with_config(&DatabaseConfig {
        url,
        max_connections: 1,
        timeouts: DatabaseTimeouts {
            acquire_secs: 1,
            ..Default::default()
        },
    })
    .await;
    assert!(
        result.is_err(),
        "four slots cannot serve the five runtime pools"
    );
    let (remaining,): (i64,) =
        sqlx_core::query_as::query_as("SELECT count(*) FROM pg_stat_activity WHERE usename = $1")
            .bind(&role)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        remaining, 0,
        "failed startup must close its retained sessions"
    );
    sqlx_core::query::query(&format!("DROP ROLE {role}"))
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn hot_reads_have_configured_concurrency() {
    let store = Store::connect_with_config(&DatabaseConfig {
        url: std::env::var("DATABASE_URL").unwrap(),
        max_connections: 2,
        timeouts: DatabaseTimeouts {
            acquire_secs: 1,
            ..Default::default()
        },
    })
    .await
    .unwrap();
    let account = test_account(&store, "hot-concurrency").await;
    let event = insert_message(&store, account, "!hot:localhost", 1, "fixture").await;
    let first_read = store.read_pool().acquire().await.unwrap();
    tokio::time::timeout(Duration::from_millis(500), store.get_event(account, &event))
        .await
        .expect("second hot read slot is available")
        .unwrap();
    drop(first_read);
    let pool = raw_pool().await;
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn no_op_purge_retries_preserve_rejoined_backfill_cursor() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "cursor-retry").await;
    let room = "!cursor-retry:localhost";
    let old = insert_message(&store, account, room, 1, "old history").await;
    store
        .save_room_backfill(account, room, Some(("old", None)), true, 1, PageSpeed::Fast)
        .await
        .unwrap();
    // Fail final intent removal after the event batch has committed.
    let function = format!("fail_completion_{}", account.simple());
    let mut fixture = TriggerFixture::new(&function);
    sqlx_core::query::query(&format!(
        "CREATE FUNCTION {function}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         IF OLD.account_id = '{account}'::uuid THEN RAISE EXCEPTION 'completion fixture'; \
         END IF; RETURN OLD; END $$"
    ))
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(&format!(
        "CREATE TRIGGER {function} BEFORE DELETE ON room_purge_intents FOR EACH ROW EXECUTE FUNCTION {function}()"
    )).execute(&pool).await.unwrap();
    assert!(store.purge_room(account, room).await.is_err());
    assert!(store.get_event(account, &old).await.unwrap().is_none());
    assert!(store
        .get_room_backfill(account, room)
        .await
        .unwrap()
        .is_none());
    let fresh = insert_message(&store, account, room, 2, "rejoined history").await;
    store
        .save_room_backfill(account, room, Some(("new", None)), true, 7, PageSpeed::Fast)
        .await
        .unwrap();
    // A persistently failing retry has no old events left to delete.
    assert!(store.purge_room(account, room).await.is_err());
    let cursor = store
        .get_room_backfill(account, room)
        .await
        .unwrap()
        .unwrap();
    assert!(cursor.complete);
    assert_eq!(cursor.oldest_seen_token.as_deref(), Some("new"));
    assert_eq!(cursor.events_backfilled, 7);
    fixture.remove(&pool).await;
    store.purge_room(account, room).await.unwrap();
    let cursor = store
        .get_room_backfill(account, room)
        .await
        .unwrap()
        .unwrap();
    assert!(cursor.complete);
    assert_eq!(cursor.oldest_seen_token.as_deref(), Some("new"));
    assert_eq!(cursor.events_backfilled, 7);
    assert!(store.get_event(account, &fresh).await.unwrap().is_some());
    cleanup_account(&pool, account).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn trigger_fixture_cleans_up_after_panicking_test() {
    let store = bounded_store(DatabaseTimeouts::default()).await;
    let pool = raw_pool().await;
    let account = test_account(&store, "after-fixture-panic").await;
    for attach_trigger in [false, true] {
        let function = format!("panic_fixture_{}", Uuid::new_v4().simple());
        let task_function = function.clone();
        let task_pool = pool.clone();
        // A separate task covers panic during partial setup and after installing
        // the trigger without failing the harness or affecting other accounts.
        let panic = tokio::spawn(async move {
            let _fixture = TriggerFixture::new(&task_function);
            sqlx_core::query::query(&format!(
                "CREATE FUNCTION {task_function}() RETURNS trigger LANGUAGE plpgsql AS $$ \
                 BEGIN IF NEW.account_id = '{account}'::uuid THEN RAISE EXCEPTION 'fixture leaked'; \
                 END IF; RETURN NEW; END $$"
            )).execute(&task_pool).await.unwrap();
            if attach_trigger {
                sqlx_core::query::query(&format!(
                    "CREATE TRIGGER {task_function} BEFORE INSERT ON room_purge_intents \
                     FOR EACH ROW EXECUTE FUNCTION {task_function}()"
                )).execute(&task_pool).await.unwrap();
            }
            panic!("intentional fixture cleanup test");
        }).await.unwrap_err();
        assert!(panic.is_panic());
        let remaining: i64 = sqlx_core::query_scalar::query_scalar(
            "SELECT count(*) FROM pg_proc WHERE proname = $1",
        )
        .bind(&function)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            remaining, 0,
            "function and dependent trigger must be removed"
        );
        store
            .queue_room_purge(account, "!after-panic:localhost")
            .await
            .unwrap();
    }
    cleanup_account(&pool, account).await;
}
