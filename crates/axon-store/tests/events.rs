//! Integration tests for the event store + re-decryption queue plumbing.
//!
//! These require a running Postgres and are `#[ignore]`d by default so the
//! normal `cargo test` stays database-free. Run them with:
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store -- --ignored
//! ```

mod common;

use axon_store::{
    EventCiphertext, EventCrypto, NewEvent, RoomStateUpsert, TimelineCursor, UtdReasonUpdate,
};
use common::insert_message;
use serde_json::{json, Value};
use sqlx_core::row::Row;
use sqlx_postgres::PgPool;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn outgoing_key_withholding_survives_send_before_sync_and_is_scoped() {
    let store = common::migrated_store().await;
    let sender = common::test_account(&store, "outgoing-key-withheld").await;
    let other = common::test_account(&store, "other-key-withheld").await;
    let room_id = "!key-withheld:localhost";
    let event_id = "$outbound-key-withheld:localhost";
    store
        .record_outgoing_room_key_withheld(sender, room_id, event_id, (3, 2))
        .await
        .unwrap();
    assert_eq!(
        store
            .outgoing_room_key_withheld(sender, room_id, event_id)
            .await
            .unwrap(),
        Some((3, 2))
    );
    assert_eq!(
        store
            .outgoing_room_key_withheld(other, room_id, event_id)
            .await
            .unwrap(),
        None
    );
    let pool = common::raw_pool().await;
    sqlx_core::query::query(
        "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event)
         SELECT account_id, $3, $4, '@alice:localhost', 1, 'm.room.message', '{}'
         FROM accounts WHERE account_id IN ($1, $2)",
    )
    .bind(sender)
    .bind(other)
    .bind(event_id)
    .bind(room_id)
    .execute(&pool)
    .await
    .unwrap();
    store
        .record_outgoing_room_key_withheld(sender, room_id, event_id, (1, 1))
        .await
        .unwrap();
    let page = store
        .room_timeline(sender, room_id, None, 10)
        .await
        .unwrap();
    assert_eq!(page[0].room_key_withheld, Some((3, 2)));
    assert_eq!(
        store
            .get_event(other, event_id)
            .await
            .unwrap()
            .unwrap()
            .room_key_withheld,
        None
    );
    sqlx_core::query::query("DELETE FROM events WHERE account_id = $1 AND event_id = $2")
        .bind(sender)
        .bind(event_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .outgoing_room_key_withheld(sender, room_id, event_id)
            .await
            .unwrap(),
        None
    );
    common::cleanup_account(&pool, sender).await;
    common::cleanup_account(&pool, other).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn trust_refused_retry_is_scoped_paged_and_checkpointed() {
    let store = common::migrated_store().await;
    let account = common::test_account(&store, "trust-retry").await;
    let other = common::test_account(&store, "other-trust-retry").await;
    let pool = common::raw_pool().await;

    sqlx_core::query::query(
        "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, utd_reason) \
         SELECT $1, '$trust-' || i, '!room:localhost', \
             CASE WHEN i = 130 THEN '@bob:localhost' ELSE '@alice:localhost' END, \
             131 - i, 'm.room.encrypted', '{}', \
             CASE WHEN i = 131 THEN 'missing_key' ELSE 'sender_not_trusted' END \
         FROM generate_series(1, 131) AS i ORDER BY i",
    )
    .bind(account)
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(
        "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, utd_reason) \
         VALUES ($1, '$unrelated', '!room:localhost', '@bob:localhost', 1, 'm.room.encrypted', '{}', 'sender_not_trusted')",
    )
    .bind(other)
    .execute(&pool)
    .await
    .unwrap();

    let bob = store
        .trust_refused_batch(account, Some("@bob:localhost"), 0)
        .await
        .unwrap();
    assert_eq!(bob.len(), 1);
    assert_eq!(bob[0].event_id, "$trust-130");
    assert!(bob[0].trust_refused);
    assert!(store
        .trust_refused_batch(account, Some("@unknown:localhost"), 0)
        .await
        .unwrap()
        .is_empty());

    assert_eq!(
        store.trust_refused_retry_cursor(account).await.unwrap(),
        None
    );
    store
        .set_exclude_insecure_devices(account, true)
        .await
        .unwrap();
    store
        .set_exclude_insecure_devices(account, false)
        .await
        .unwrap();
    assert_eq!(
        store.trust_refused_retry_cursor(account).await.unwrap(),
        Some(0)
    );
    let first = store.trust_refused_batch(account, None, 0).await.unwrap();
    assert_eq!(first.len(), 128);
    assert_eq!(first[0].event_id, "$trust-1");
    assert_eq!(first[127].event_id, "$trust-128");
    let first_end = first[127].id;
    assert!(store
        .checkpoint_trust_refused_retry(account, 0, Some(first_end))
        .await
        .unwrap());
    store
        .set_exclude_insecure_devices(account, false)
        .await
        .unwrap();
    let reopened = common::migrated_store().await;
    let cursor = reopened
        .trust_refused_retry_cursor(account)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cursor, first_end);
    let last = reopened
        .trust_refused_batch(account, None, cursor)
        .await
        .unwrap();
    assert_eq!(
        last.iter()
            .map(|row| row.event_id.as_str())
            .collect::<Vec<_>>(),
        ["$trust-129", "$trust-130"]
    );
    assert!(reopened
        .trust_refused_batch(account, None, last[1].id)
        .await
        .unwrap()
        .is_empty());
    let startup = store
        .pending_utds_for_startup_attempt(account, true, false)
        .await
        .unwrap();
    assert_eq!(startup.len(), 1);
    assert_eq!(startup[0].event_id, "$trust-131");

    store
        .set_exclude_insecure_devices(account, true)
        .await
        .unwrap();
    assert_eq!(
        store.trust_refused_retry_cursor(account).await.unwrap(),
        None
    );
    assert!(!reopened
        .checkpoint_trust_refused_retry(account, cursor, Some(last[1].id))
        .await
        .unwrap());
    store
        .set_exclude_insecure_devices(account, false)
        .await
        .unwrap();
    assert_eq!(
        store.trust_refused_retry_cursor(account).await.unwrap(),
        Some(0)
    );
    assert!(store
        .checkpoint_trust_refused_retry(account, 0, None)
        .await
        .unwrap());
    assert_eq!(
        store.trust_refused_retry_cursor(account).await.unwrap(),
        None
    );
}

async fn read_event(pool: &PgPool, account_id: Uuid, event_id: &str) -> (Option<Value>, String) {
    let row = sqlx_core::query::query(
        "SELECT content, event_type FROM events WHERE account_id = $1 AND event_id = $2",
    )
    .bind(account_id)
    .bind(event_id)
    .fetch_one(pool)
    .await
    .expect("read event");
    (
        row.try_get::<Option<Value>, _>("content").expect("content"),
        row.try_get::<String, _>("event_type").expect("event_type"),
    )
}

/// The full life cycle: a UTD lands with `content = NULL` and a session id, the
/// queue finds it, back-fills it, and the `content IS NULL` guard then makes the
/// update idempotent (no clobbering an already-decrypted row).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pending_utd_is_found_then_back_filled_idempotently() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    // Unique per run so repeated runs don't collide.
    let user = format!("@utd-{}:localhost", Uuid::new_v4());
    let account = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("upsert account");
    let account_id = account.account_id;

    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = format!("$evt-{}:localhost", Uuid::new_v4());
    let session_id = format!("session-{}", Uuid::new_v4());

    // Insert a UTD by first constructing the raw_event with the session_id
    // (which is needed for the queue to find it) and then upserting with
    // `content = NULL` (which is needed for the back-fill guard).
    let raw_event = json!({
        "type": "m.room.encrypted",
        "event_id": event_id,
        "sender": "@alice:localhost",
        "content": { "algorithm": "m.megolm.v1.aes-sha2", "session_id": session_id }
    });
    let arrival_order = store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type: "m.room.encrypted",
            content: None, // content is NULL for pending UTD
            raw_event: raw_event.clone(),
            megolm_session_id: Some(&session_id),
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert UTD");

    // The queue finds it by session...
    let by_session = store
        .pending_utds_for_session(account_id, &room_id, &session_id)
        .await
        .expect("pending by session");
    assert_eq!(by_session.len(), 1);
    assert_eq!(by_session[0].event_id, event_id);
    assert_eq!(by_session[0].room_id, room_id);
    assert_eq!(by_session[0].raw_event, raw_event);

    // ...and the startup sweep finds it among the account's backlog.
    let by_account = store
        .pending_utds_for_account(account_id)
        .await
        .expect("pending by account");
    assert!(by_account.iter().any(|p| p.event_id == event_id));
    let startup = store
        .pending_utds_for_startup_attempt(account_id, false, false)
        .await
        .expect("pending startup");
    assert!(startup.iter().any(|p| p.event_id == event_id));

    let marked = store
        .mark_utd_startup_redecrypt_attempted(account_id, &[arrival_order])
        .await
        .expect("mark startup attempted");
    assert_eq!(marked, 1);
    assert!(store
        .pending_utds_for_startup_attempt(account_id, false, false)
        .await
        .expect("pending startup after mark")
        .is_empty());
    assert_eq!(
        store
            .pending_utds_for_session(account_id, &room_id, &session_id)
            .await
            .expect("pending by session after mark")
            .len(),
        1,
        "startup marker must not suppress fresh room-key arrival retries"
    );
    assert_eq!(
        store
            .pending_utds_for_account(account_id)
            .await
            .expect("all pending after mark")
            .len(),
        1,
        "manual/recovery retries must ignore the startup marker"
    );

    // Two retries may have selected the same pending row. Only the one that
    // commits the back-fill can report its arrival order to live subscribers.
    let content = json!({ "msgtype": "m.text", "body": "decrypted!" });
    let retry = || {
        store.update_decrypted_event(
            account_id,
            &event_id,
            &content,
            "m.room.message",
            Some("decrypted!"),
            None,
        )
    };
    let (first, second) = tokio::join!(retry(), retry());
    let transitions: Vec<_> = [first.expect("first retry"), second.expect("second retry")]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(transitions, [arrival_order]);

    // Row is no longer pending, and content/type were written.
    assert!(store
        .pending_utds_for_session(account_id, &room_id, &session_id)
        .await
        .expect("pending after flip")
        .is_empty());
    let (stored_content, stored_type) = read_event(&pool, account_id, &event_id).await;
    assert_eq!(stored_content, Some(content.clone()));
    assert_eq!(stored_type, "m.room.message");

    // Guard/idempotency: a second update can't clobber the decrypted row
    // (the `content IS NULL` guard no longer matches).
    let unchanged = store
        .update_decrypted_event(
            account_id,
            &event_id,
            &json!({ "body": "SHOULD NOT OVERWRITE" }),
            "m.room.redaction",
            Some("SHOULD NOT OVERWRITE"),
            None,
        )
        .await
        .expect("guarded update");
    assert_eq!(unchanged, None);
    let (after_content, after_type) = read_event(&pool, account_id, &event_id).await;
    assert_eq!(after_content, Some(content));
    assert_eq!(after_type, "m.room.message");

    // And re-delivering the original UTD envelope must not reset content to NULL
    // (upsert is ON CONFLICT DO NOTHING).
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type: "m.room.encrypted",
            content: None,
            raw_event,
            megolm_session_id: Some(&session_id),
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("re-upsert UTD");
    assert!(store
        .pending_utds_for_session(account_id, &room_id, &session_id)
        .await
        .expect("pending after re-upsert")
        .is_empty());

    common::cleanup_account(&pool, account_id).await;
}

/// Cursor pagination over a room timeline: pages are reverse-chronological,
/// non-overlapping, and stable across calls.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_timeline_paginates_reverse_chronologically() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@tl-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // Five events, ascending in time.
    let base_ts = 1_700_000_000_000;
    for i in 0..5 {
        insert_message(
            &store,
            account_id,
            &room_id,
            base_ts + i,
            &format!("msg {i}"),
        )
        .await;
    }

    // Walk the timeline in pages of 2, newest first.
    let mut seen: Vec<i64> = Vec::new();
    let mut cursor: Option<TimelineCursor> = None;
    loop {
        let page = store
            .room_timeline(account_id, &room_id, cursor, 2)
            .await
            .expect("page");
        if page.is_empty() {
            break;
        }
        // Each page is strictly descending by origin_ts.
        for w in page.windows(2) {
            assert!(w[0].origin_ts > w[1].origin_ts, "page not descending");
        }
        cursor = Some(page.last().unwrap().cursor());
        seen.extend(page.iter().map(|r| r.origin_ts));
    }

    // All five, newest→oldest, no overlap or skips.
    assert_eq!(
        seen,
        vec![base_ts + 4, base_ts + 3, base_ts + 2, base_ts + 1, base_ts]
    );

    common::cleanup_account(&pool, account_id).await;
}

/// The `id` tiebreaker: events sharing one `origin_ts` paginate stably — ordered
/// by `id` descending, with no overlap or skip across a page boundary that falls
/// *inside* the tie group. (The reverse-chron test above uses distinct
/// timestamps, so it never actually exercises the tiebreaker.)
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_timeline_tiebreaks_same_timestamp_by_id() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@tie-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // Four events sharing one origin_ts — only `id` distinguishes them. Inserts
    // get ascending BIGSERIAL ids, so insertion order == id order.
    let ts = 1_700_000_000_000;
    let mut ids = Vec::new();
    for i in 0..4 {
        ids.push(insert_message(&store, account_id, &room_id, ts, &format!("same-ts {i}")).await);
    }

    // Pages of 2 — the boundary lands inside the tie group.
    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<TimelineCursor> = None;
    loop {
        let page = store
            .room_timeline(account_id, &room_id, cursor, 2)
            .await
            .expect("page");
        if page.is_empty() {
            break;
        }
        // All share origin_ts, so ordering is purely by id, descending.
        for w in page.windows(2) {
            assert_eq!(w[0].origin_ts, w[1].origin_ts);
            assert!(w[0].id > w[1].id, "tie group not ordered by id desc");
        }
        cursor = Some(page.last().unwrap().cursor());
        seen.extend(page.iter().map(|r| r.event_id.clone()));
    }

    // Every event exactly once, newest-inserted (highest id) first.
    let mut expected = ids.clone();
    expected.reverse();
    assert_eq!(seen, expected, "tiebroken order wrong or page overlap/skip");

    common::cleanup_account(&pool, account_id).await;
}

/// A redacted event is masked at read time — content/body cleared and
/// `redaction_event_id` set — while its ciphertext sibling survives untouched.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_timeline_masks_redacted_events() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@red-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let target = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "secret").await;

    // The target started as an encrypted event, so it has a ciphertext sibling.
    store
        .insert_event_ciphertext(&EventCiphertext {
            account_id,
            event_id: &target,
            room_id: &room_id,
            algorithm: "m.megolm.v1.aes-sha2",
            sender_key: Some("CURVE25519"),
            session_id: Some("session-xyz"),
            ciphertext: json!({ "algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "BASE64" }),
        })
        .await
        .expect("ciphertext sibling");

    // A redaction event pointing at the target.
    let redaction_id = format!("$red-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &redaction_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_500,
            event_type: "m.room.redaction",
            content: Some(json!({ "reason": "oops" })),
            raw_event: json!({ "type": "m.room.redaction", "redacts": target }),
            megolm_session_id: None,
            redacts: Some(&target),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert redaction");

    let timeline = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");

    let masked = timeline
        .iter()
        .find(|r| r.event_id == target)
        .expect("target present");
    assert!(masked.content.is_none(), "content should be masked");
    assert!(
        masked.decrypted_body_text.is_none(),
        "body should be masked"
    );
    assert_eq!(
        masked.redaction_event_id.as_deref(),
        Some(redaction_id.as_str())
    );

    // The ciphertext sibling is untouched by the read-time masking.
    let ct_count: i64 = sqlx_core::query::query(
        "SELECT count(*) AS c FROM event_ciphertext WHERE account_id = $1 AND event_id = $2",
    )
    .bind(account_id)
    .bind(&target)
    .fetch_one(&pool)
    .await
    .expect("count ciphertext")
    .try_get("c")
    .expect("c");
    assert_eq!(ct_count, 1);

    common::cleanup_account(&pool, account_id).await;
}

/// A standalone `m.room.redaction` row is collapsed out of the page like an
/// `m.replace` edit or `m.reaction` annotation (M8): it carries no displayable
/// body of its own (just a `redacts` pointer), and its effect already surfaces
/// on the target row via `redaction_event_id`/masking, so leaving it un-collapsed
/// would just be a blank row — the bug bridges/bots hit when they redact-and-
/// repost instead of sending `m.replace` edits.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_timeline_collapses_standalone_redaction_events() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@redcol-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let target = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "secret").await;

    let redaction_id = format!("$red-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &redaction_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_500,
            event_type: "m.room.redaction",
            content: Some(json!({ "reason": "oops" })),
            raw_event: json!({ "type": "m.room.redaction", "redacts": target }),
            megolm_session_id: None,
            redacts: Some(&target),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert redaction");

    let timeline = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");

    assert!(
        timeline.iter().all(|r| r.event_id != redaction_id),
        "the redaction event itself must not appear as its own row"
    );
    assert!(
        timeline.iter().any(|r| r.event_id == target),
        "the redacted target row must still be present (masked)"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// A redacted row reports where its redaction arrived (#1273). The timeline
/// strips the redaction's own row, so this is the only way a client can name
/// it in a read receipt. A row redacted twice reports the redaction that
/// arrived *last*, even when its `origin_ts` is older, because a receipt for
/// that one covers both.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_timeline_reports_the_latest_redactions_arrival_order() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@redord-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let kept = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "kept").await;
    let target = insert_message(&store, account_id, &room_id, 1_700_000_000_100, "gone").await;

    let redact = |redaction_id: String, origin_ts: i64| {
        let store = &store;
        let room_id = &room_id;
        let target = &target;
        async move {
            let arrival = store
                .upsert_event(&NewEvent {
                    event_id: &redaction_id,
                    room_id,
                    account_id,
                    sender: "@alice:localhost",
                    origin_ts,
                    event_type: "m.room.redaction",
                    content: Some(json!({})),
                    raw_event: json!({ "type": "m.room.redaction", "redacts": target }),
                    megolm_session_id: None,
                    redacts: Some(target),
                    relates_to: None,
                    decrypted_body_text: None,
                })
                .await
                .expect("insert redaction");
            (redaction_id, arrival)
        }
    };
    let (_first, first_arrival) = redact(
        format!("$red1-{}:localhost", Uuid::new_v4()),
        1_700_000_000_900,
    )
    .await;
    // Arrives later but is stamped earlier, so only arrival order picks it.
    let (second, second_arrival) = redact(
        format!("$red2-{}:localhost", Uuid::new_v4()),
        1_700_000_000_500,
    )
    .await;
    assert!(second_arrival > first_arrival);

    let timeline = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");

    let redacted = timeline
        .iter()
        .find(|r| r.event_id == target)
        .expect("target present");
    assert_eq!(
        redacted.redaction_event_id.as_deref(),
        Some(second.as_str())
    );
    assert_eq!(redacted.redaction_arrival_order, Some(second_arrival));
    // ADR 0089's amendment rests on this: a redaction arrives above the row it
    // redacted, so naming it acknowledges more than the row did.
    assert!(redacted.id < second_arrival);

    let untouched = timeline
        .iter()
        .find(|r| r.event_id == kept)
        .expect("unredacted row present");
    assert_eq!(untouched.redaction_event_id, None);
    assert_eq!(untouched.redaction_arrival_order, None);

    common::cleanup_account(&pool, account_id).await;
}

/// The crypto sibling tables upsert from EncryptionInfo and cascade-delete with
/// their event row.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn event_crypto_siblings_upsert_and_cascade() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@cry-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "hi").await;

    // Helper: read back the coarse state + the M7c verdict.
    let read_back = |account_id, event_id: String| {
        let pool = pool.clone();
        async move {
            let row = sqlx_core::query::query(
                "SELECT verification_state AS v, sender_trust AS t FROM event_sender_device_keys \
                 WHERE account_id = $1 AND event_id = $2",
            )
            .bind(account_id)
            .bind(&event_id)
            .fetch_one(&pool)
            .await
            .expect("device row");
            let state: String = row.try_get("v").expect("v");
            let trust: Option<String> = row.try_get("t").expect("t");
            (state, trust)
        }
    };

    // Initial write with no verdict yet (e.g. a UTD persisted before decryption).
    // The upsert returns the effective stored verdict — still NULL here.
    let returned = store
        .upsert_event_crypto(&EventCrypto {
            account_id,
            event_id: &event_id,
            session_id: Some("session-1"),
            curve25519_key: Some("CURVE"),
            ed25519_key: Some("ED"),
            forwarded: false,
            forwarder_user_id: None,
            forwarder_device_id: None,
            device_id: Some("DEVICEA"),
            verification_state: "unverified",
            sender_trust: None,
        })
        .await
        .expect("crypto insert");
    assert_eq!(returned, None, "no verdict recorded yet");

    // Re-decryption first records a verdict: a NULL snapshot is populated, and the
    // upsert returns the newly-stored verdict (the value a live frame would emit).
    let returned = store
        .upsert_event_crypto(&EventCrypto {
            account_id,
            event_id: &event_id,
            session_id: Some("session-1"),
            curve25519_key: Some("CURVE"),
            ed25519_key: Some("ED"),
            forwarded: false,
            forwarder_user_id: None,
            forwarder_device_id: None,
            device_id: Some("DEVICEA"),
            verification_state: "unverified",
            sender_trust: Some("unverified"),
        })
        .await
        .expect("crypto upsert (populate null)");
    assert_eq!(returned.as_deref(), Some("unverified"));
    let (state, trust) = read_back(account_id, event_id.clone()).await;
    assert_eq!(state, "unverified");
    assert_eq!(
        trust.as_deref(),
        Some("unverified"),
        "a NULL snapshot is populated by the first non-null verdict"
    );

    // A duplicate delivery whose *newly-derived* trust differs (the device is
    // verified afterwards) must NOT rewrite the immutable at-decrypt snapshot. The
    // coarse legacy `verification_state` still overwrites, but `sender_trust` is
    // frozen — and crucially the upsert RETURNS the frozen verdict, not the fresh
    // one, so the live `timeline.event` frame agrees with the persisted snapshot
    // and HTTP reads (ADR 0031).
    let returned = store
        .upsert_event_crypto(&EventCrypto {
            account_id,
            event_id: &event_id,
            session_id: Some("session-1"),
            curve25519_key: Some("CURVE"),
            ed25519_key: Some("ED"),
            forwarded: false,
            forwarder_user_id: None,
            forwarder_device_id: None,
            device_id: Some("DEVICEA"),
            verification_state: "verified",
            sender_trust: Some("verified"),
        })
        .await
        .expect("crypto upsert (freeze)");
    assert_eq!(
        returned.as_deref(),
        Some("unverified"),
        "the upsert returns the frozen verdict a live frame must emit, not the fresh one"
    );
    let (state, trust) = read_back(account_id, event_id.clone()).await;
    assert_eq!(
        state, "verified",
        "coarse verification_state still overwrites"
    );
    assert_eq!(
        trust.as_deref(),
        Some("unverified"),
        "the immutable sender_trust snapshot keeps its first non-null verdict"
    );

    // Deleting the event cascades to both sibling tables.
    sqlx_core::query::query("DELETE FROM events WHERE account_id = $1 AND event_id = $2")
        .bind(account_id)
        .bind(&event_id)
        .execute(&pool)
        .await
        .expect("delete event");
    for table in ["event_megolm_session", "event_sender_device_keys"] {
        let n: i64 = sqlx_core::query::query(&format!(
            "SELECT count(*) AS c FROM {table} WHERE account_id = $1 AND event_id = $2"
        ))
        .bind(account_id)
        .bind(&event_id)
        .fetch_one(&pool)
        .await
        .expect("count sibling")
        .try_get("c")
        .expect("c");
        assert_eq!(n, 0, "{table} should cascade-delete");
    }

    common::cleanup_account(&pool, account_id).await;
}

/// M7c: `event_sender_trust` reads the at-decrypt snapshot back — the sender is
/// always present (it's on `events`), the sibling fields appear once a crypto row
/// is written, and an unknown event is `None`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn event_sender_trust_reads_snapshot() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@trust-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "hi").await;

    // Before any crypto sibling: the row exists (sender set) but no verdict.
    let pre = store
        .event_sender_trust(account_id, &event_id)
        .await
        .expect("query")
        .expect("event exists");
    assert_eq!(pre.sender, "@alice:localhost");
    assert_eq!(pre.verification_state, None);
    assert_eq!(pre.sender_trust, None);
    assert_eq!(pre.session_id, None);
    assert_eq!(pre.forwarded, None);

    // After a crypto sibling with a verdict, the snapshot fields come back —
    // including the Megolm session provenance from the sibling session row.
    store
        .upsert_event_crypto(&EventCrypto {
            account_id,
            event_id: &event_id,
            session_id: Some("session-7"),
            curve25519_key: Some("CURVE"),
            ed25519_key: Some("ED"),
            forwarded: true,
            forwarder_user_id: Some("@carol:localhost"),
            forwarder_device_id: Some("CAROLDEVICE"),
            device_id: Some("BOBDEVICE"),
            verification_state: "unverified",
            sender_trust: Some("verification_violation"),
        })
        .await
        .expect("crypto insert");

    let post = store
        .event_sender_trust(account_id, &event_id)
        .await
        .expect("query")
        .expect("event exists");
    assert_eq!(post.device_id.as_deref(), Some("BOBDEVICE"));
    assert_eq!(post.verification_state.as_deref(), Some("unverified"));
    assert_eq!(post.sender_trust.as_deref(), Some("verification_violation"));
    // Megolm session provenance (the spec's content-authentication evidence).
    assert_eq!(post.session_id.as_deref(), Some("session-7"));
    assert_eq!(post.forwarded, Some(true));
    assert_eq!(post.forwarder_user_id.as_deref(), Some("@carol:localhost"));
    assert_eq!(post.forwarder_device_id.as_deref(), Some("CAROLDEVICE"));

    // An unknown event is None (a 404 at the API).
    let missing = store
        .event_sender_trust(account_id, "$nope:localhost")
        .await
        .expect("query");
    assert!(missing.is_none());

    common::cleanup_account(&pool, account_id).await;
}

/// Issue #59: the `mismatched_sender` verdict passes the column's CHECK
/// constraint and reads back as stored, with no device id (the SDK withholds it
/// for a session owned by another user).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn event_sender_trust_stores_mismatched_sender() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;

    let user = format!("@mismatch-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let event_id = insert_message(&store, account_id, &room_id, 1_700_000_000_000, "hi").await;

    let returned = store
        .upsert_event_crypto(&EventCrypto {
            account_id,
            event_id: &event_id,
            session_id: Some("bridge-session"),
            curve25519_key: Some("CURVE"),
            ed25519_key: Some("ED"),
            forwarded: false,
            forwarder_user_id: None,
            forwarder_device_id: None,
            device_id: None,
            verification_state: "unverified",
            sender_trust: Some("mismatched_sender"),
        })
        .await
        .expect("the CHECK constraint accepts mismatched_sender");
    assert_eq!(returned.as_deref(), Some("mismatched_sender"));

    let snap = store
        .event_sender_trust(account_id, &event_id)
        .await
        .expect("query")
        .expect("event exists");
    assert_eq!(snap.sender_trust.as_deref(), Some("mismatched_sender"));
    assert_eq!(snap.verification_state.as_deref(), Some("unverified"));
    assert_eq!(snap.device_id, None);

    common::cleanup_account(&pool, account_id).await;
}

// ── get_event_by_mxc_url ────────────────────────────────────────────────────

async fn insert_image_event(
    store: &axon_store::Store,
    account_id: Uuid,
    room_id: &str,
    content: serde_json::Value,
) -> String {
    insert_event_with_type(store, account_id, room_id, "m.room.message", content).await
}

async fn insert_event_with_type(
    store: &axon_store::Store,
    account_id: Uuid,
    room_id: &str,
    event_type: &str,
    content: serde_json::Value,
) -> String {
    let event_id = format!("$img-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_000,
            event_type,
            content: Some(content.clone()),
            raw_event: json!({ "type": event_type, "content": content }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert event");
    event_id
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_plain_media() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-plain").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    let event_id = insert_image_event(
        &store,
        account_id,
        &room_id,
        json!({ "msgtype": "m.image", "body": "photo.jpg", "url": mxc }),
    )
    .await;

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup");
    assert!(found.is_some(), "should find plain-media event");
    assert_eq!(found.unwrap().event_id, event_id);

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_encrypted_media() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-enc").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    // Encrypted images have no top-level `url`; the MXC lives in `file.url`.
    let content = json!({
        "msgtype": "m.image",
        "body": "secret.jpg",
        "file": {
            "url": mxc,
            "key": { "kty": "oct", "alg": "A256CTR", "k": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "key_ops": ["encrypt","decrypt"], "ext": true },
            "iv": "AAAAAAAAAAAAAAAAAAAAAA==",
            "hashes": { "sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" },
            "v": "v2"
        }
    });
    let event_id = insert_image_event(&store, account_id, &room_id, content).await;

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup");
    assert!(found.is_some(), "should find encrypted-media event");
    let row = found.unwrap();
    assert_eq!(row.event_id, event_id);
    // Caller extracts content.file to pass to the media proxy for decryption.
    let file = row.content.unwrap();
    assert!(file.get("file").is_some(), "content.file should be present");

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_plain_thumbnail() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-plain-thumb").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    let content = json!({
        "msgtype": "m.video",
        "body": "clip.mp4",
        "url": "mxc://example.org/plain-video",
        "info": { "thumbnail_url": mxc }
    });
    let event_id = insert_image_event(&store, account_id, &room_id, content).await;

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup")
        .expect("plain thumbnail event");
    assert_eq!(found.event_id, event_id);

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_custom_reaction_boundaries() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let owner = common::test_account(&store, "mxc-reaction").await;
    let other = common::test_account(&store, "mxc-reaction-other").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
    let annotation = json!({ "m.relates_to": {
        "rel_type": "m.annotation", "event_id": "$target:localhost", "key": mxc
    }});

    // A lookalike field on an unrelated event must not authorize a download.
    insert_event_with_type(
        &store,
        owner,
        &room_id,
        "m.room.message",
        annotation.clone(),
    )
    .await;
    insert_event_with_type(
        &store,
        owner,
        &room_id,
        "m.reaction",
        json!({
            "m.relates_to": { "rel_type": "m.reference", "key": mxc }
        }),
    )
    .await;
    assert!(store
        .get_event_by_mxc_url(owner, &mxc)
        .await
        .unwrap()
        .is_none());

    let reaction = insert_event_with_type(&store, owner, &room_id, "m.reaction", annotation).await;
    assert_eq!(
        store
            .get_event_by_mxc_url(owner, &mxc)
            .await
            .unwrap()
            .unwrap()
            .event_id,
        reaction
    );
    assert!(store
        .get_event_by_mxc_url(other, &mxc)
        .await
        .unwrap()
        .is_none());

    let user_id = store.get_account(owner).await.unwrap().unwrap().user_id;
    for membership in ["leave", "ban", "join"] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id: owner,
                room_id: &room_id,
                event_type: "m.room.member",
                state_key: &user_id,
                sender: &user_id,
                event_id: "$membership:localhost",
                origin_ts: 1,
                content: Some(json!({ "membership": membership })),
            })
            .await
            .unwrap();
        let found = store.get_event_by_mxc_url(owner, &mxc).await.unwrap();
        assert_eq!(found.is_some(), membership == "join");
    }
    // Missing/undecrypted content is never an eligible candidate, and must
    // not prevent another usable reference from being found.
    sqlx_core::query::query(
        "UPDATE events SET content = NULL WHERE account_id = $1 AND event_id = $2",
    )
    .bind(owner)
    .bind(&reaction)
    .execute(&pool)
    .await
    .unwrap();
    assert!(store
        .get_event_by_mxc_url(owner, &mxc)
        .await
        .unwrap()
        .is_none());
    let active = insert_event_with_type(&store, owner, &room_id, "m.reaction", json!({
        "m.relates_to": { "rel_type": "m.annotation", "event_id": "$target:localhost", "key": mxc }
    })).await;
    assert_eq!(
        store
            .get_event_by_mxc_url(owner, &mxc)
            .await
            .unwrap()
            .unwrap()
            .event_id,
        active
    );
    for malformed in [
        "https://example.org/media",
        "mxc:///empty",
        "mxc://example.org/a/b",
    ] {
        insert_event_with_type(&store, owner, &room_id, "m.reaction", json!({
            "m.relates_to": { "rel_type": "m.annotation", "event_id": "$target", "key": malformed }
        })).await;
        assert!(store
            .get_event_by_mxc_url(owner, malformed)
            .await
            .unwrap()
            .is_none());
    }

    let oversized = format!("mxc://example.org/{}", "x".repeat(8192));
    insert_event_with_type(
        &store,
        owner,
        &room_id,
        "m.reaction",
        json!({
            "m.relates_to": { "rel_type": "m.annotation", "event_id": "$target", "key": oversized }
        }),
    )
    .await;
    assert!(store
        .get_event_by_mxc_url(owner, &oversized)
        .await
        .unwrap()
        .is_none());

    // A reaction must never mask an encrypted attachment's descriptor, even
    // when the reaction arrived first and has the lower event-row id.
    let attachment = insert_image_event(
        &store,
        owner,
        &room_id,
        json!({
            "msgtype": "m.image", "file": { "url": mxc, "key": {} }
        }),
    )
    .await;
    assert_eq!(
        store
            .get_event_by_mxc_url(owner, &mxc)
            .await
            .unwrap()
            .unwrap()
            .event_id,
        attachment
    );

    common::cleanup_account(&pool, owner).await;
    common::cleanup_account(&pool, other).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_ignores_avatar_state_events() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-member-avatar").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    for (event_type, content) in [
        (
            "m.room.member",
            json!({ "membership": "join", "avatar_url": mxc }),
        ),
        ("m.room.avatar", json!({ "url": mxc, "file": {"url": mxc} })),
    ] {
        insert_event_with_type(&store, account_id, &room_id, event_type, content).await;
    }

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup");
    assert!(found.is_none());

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_prefers_encrypted_media_over_member_avatar_collision() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-avatar-collision").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    insert_event_with_type(
        &store,
        account_id,
        &room_id,
        "m.room.member",
        json!({ "membership": "join", "avatar_url": mxc }),
    )
    .await;
    let media_event_id = insert_image_event(
        &store,
        account_id,
        &room_id,
        json!({
            "msgtype": "m.image",
            "body": "secret.jpg",
            "file": {
                "url": mxc,
                "key": { "kty": "oct", "alg": "A256CTR", "k": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "key_ops": ["encrypt","decrypt"], "ext": true },
                "iv": "AAAAAAAAAAAAAAAAAAAAAA==",
                "hashes": { "sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" },
                "v": "v2"
            }
        }),
    )
    .await;

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup")
        .expect("encrypted media event");
    assert_eq!(found.event_id, media_event_id);
    assert!(
        found
            .content
            .as_ref()
            .and_then(|content| content.get("file"))
            .is_some(),
        "content.file should be preserved for encrypted media"
    );

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_encrypted_thumbnail() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-enc-thumb").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    let content = json!({
        "msgtype": "m.video",
        "body": "clip.mp4",
        "url": "mxc://example.org/plain-video",
        "info": {
            "thumbnail_file": {
                "url": mxc,
                "key": { "kty": "oct", "alg": "A256CTR", "k": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=", "key_ops": ["encrypt","decrypt"], "ext": true },
                "iv": "AAAAAAAAAAAAAAAAAAAAAA==",
                "hashes": { "sha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=" },
                "v": "v2"
            }
        }
    });
    let event_id = insert_image_event(&store, account_id, &room_id, content).await;

    let found = store
        .get_event_by_mxc_url(account_id, &mxc)
        .await
        .expect("lookup")
        .expect("encrypted thumbnail event");
    assert_eq!(found.event_id, event_id);
    assert_eq!(
        found
            .content
            .as_ref()
            .and_then(|content| content.pointer("/info/thumbnail_file/url"))
            .and_then(serde_json::Value::as_str),
        Some(mxc.as_str())
    );

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_returns_none_for_unknown_url() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "mxc-miss").await;

    let found = store
        .get_event_by_mxc_url(account_id, "mxc://nowhere.example/doesnotexist")
        .await
        .expect("lookup");
    assert!(found.is_none());

    common::cleanup_account(&pool, account_id).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_is_scoped_to_account() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let owner = common::test_account(&store, "mxc-owner").await;
    let other = common::test_account(&store, "mxc-other").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());

    // Insert only under `owner`.
    insert_image_event(
        &store,
        owner,
        &room_id,
        json!({ "msgtype": "m.image", "body": "photo.jpg", "url": mxc }),
    )
    .await;

    // `other` must not see it.
    let found = store
        .get_event_by_mxc_url(other, &mxc)
        .await
        .expect("lookup");
    assert!(found.is_none(), "must not cross account boundaries");

    common::cleanup_account(&pool, owner).await;
    common::cleanup_account(&pool, other).await;
}

/// Set `m.room.pinned_events` for a room to the given pinned id list.
async fn set_pinned(store: &axon_store::Store, account_id: Uuid, room_id: &str, pinned: &[&str]) {
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id,
            event_type: "m.room.pinned_events",
            state_key: "",
            event_id: &format!("$pin-{}:localhost", Uuid::new_v4()),
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "pinned": pinned })),
        })
        .await
        .expect("pinned_events state");
}

/// Pinned events are returned in the pinned list's own array order — not
/// `origin_ts` order, which is deliberately reversed here from the pin order —
/// and hydrated through the same timeline projection as any other read (issue
/// #404, ADR 0084).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pinned_events_resolves_in_pinned_list_order_and_hydrates_content() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "pinned").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());

    // Sent oldest-first (e1, e2) but pinned newest-first ([e2, e1]) so the
    // ordering assertion can't pass by accident via origin_ts.
    let e1 = insert_message(&store, account_id, &room_id, 1_000, "first").await;
    let e2 = insert_message(&store, account_id, &room_id, 2_000, "second").await;
    set_pinned(&store, account_id, &room_id, &[&e2, &e1]).await;

    let pinned = store
        .pinned_events(account_id, &room_id)
        .await
        .expect("pinned_events");
    assert_eq!(pinned.len(), 2);
    assert_eq!(pinned[0].event_id, e2);
    assert_eq!(pinned[0].decrypted_body_text.as_deref(), Some("second"));
    assert_eq!(pinned[1].event_id, e1);
    assert_eq!(pinned[1].decrypted_body_text.as_deref(), Some("first"));

    common::cleanup_account(&pool, account_id).await;
}

/// A pinned id with no matching event (never backfilled, or since purged) is
/// silently dropped rather than failing the whole read; a room with no
/// `m.room.pinned_events` state at all reads as an empty list.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn pinned_events_drops_missing_ids_and_is_empty_when_unset() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "pinned-gap").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());

    let unset = store
        .pinned_events(account_id, &room_id)
        .await
        .expect("pinned_events");
    assert!(unset.is_empty());

    let e1 = insert_message(&store, account_id, &room_id, 1_000, "kept").await;
    let missing = format!("$missing-{}:localhost", Uuid::new_v4());
    set_pinned(&store, account_id, &room_id, &[&missing, &e1]).await;

    let pinned = store
        .pinned_events(account_id, &room_id)
        .await
        .expect("pinned_events");
    assert_eq!(pinned.len(), 1);
    assert_eq!(pinned[0].event_id, e1);

    common::cleanup_account(&pool, account_id).await;
}

/// `upsert_event` reports the same arrival order for a re-delivered event.
///
/// The receipt target a client names is an `arrival_order` (ADR 0089), and the
/// live path takes it from this return value. Sync re-delivers events routinely
/// — a resumed `/sync`, a backfill overlapping the live tail — so if the
/// conflict fallback ever reported a different number (or the caller had to
/// invent one), the client would receipt a position that does not exist and the
/// room would not clear. Pins the "stable across re-delivery" half of the
/// contract, which the conflict-fallback `SELECT` is the only thing providing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn upsert_event_reports_the_same_arrival_order_on_re_delivery() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "arrival-dup").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());
    let event_id = format!("$evt-{}:localhost", Uuid::new_v4());
    let content = json!({ "msgtype": "m.text", "body": "once" });
    let ev = NewEvent {
        event_id: &event_id,
        room_id: &room_id,
        account_id,
        sender: "@alice:localhost",
        origin_ts: 1_700_000_000_000,
        event_type: "m.room.message",
        content: Some(content.clone()),
        raw_event: json!({ "type": "m.room.message", "content": content }),
        megolm_session_id: None,
        redacts: None,
        relates_to: None,
        decrypted_body_text: Some("once"),
    };

    let first = store.upsert_event(&ev).await.expect("first delivery");
    let second = store.upsert_event(&ev).await.expect("re-delivery");
    assert_eq!(
        first, second,
        "a re-delivered event keeps its arrival order (the conflict fallback \
         reads the existing row's id back)"
    );

    // And it is the row's own id — the value `EventDto::arrival_order` carries.
    let page = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, first, "the reported id is the row's id");

    common::cleanup_account(&pool, account_id).await;
}

/// Arrival order is ingest order, not `origin_ts` order.
///
/// The bridge inversion from ADR 0089: a mautrix portal emits its own state
/// events and *then* backfills the pre-existing conversation with its real,
/// older timestamps. The backfilled message is therefore **last** in arrival
/// order and **first** (oldest) in display order, and a receipt naming the
/// display-newest event does not cover it. This asserts the store keeps the two
/// orders distinct — that `id` follows the sequence and never gets quietly
/// re-derived from `origin_ts` — because every client's receipt selection is
/// built on that being true.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn arrival_order_follows_ingest_not_origin_ts() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "arrival-order").await;
    let room_id = format!("!r-{}:localhost", Uuid::new_v4());

    // Timestamps and the inversion from the LinkedIn portal in ADR 0089.
    let create = insert_message(&store, account_id, &room_id, 1_785_928_306_622, "create").await;
    let bridge = insert_message(&store, account_id, &room_id, 1_785_928_309_453, "bridge").await;
    let message = insert_message(&store, account_id, &room_id, 1_785_928_304_987, "message").await;

    let page = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");
    assert_eq!(page.len(), 3);

    let id_of = |wanted: &str| {
        page.iter()
            .find(|row| row.event_id == wanted)
            .expect("event in page")
            .id
    };
    assert!(
        id_of(&create) < id_of(&bridge) && id_of(&bridge) < id_of(&message),
        "ids ascend with ingest even though the last-ingested event is the \
         oldest by origin_ts"
    );

    // Display order (newest-first by origin_ts) disagrees with arrival order:
    // the display-newest event is the bridge one, the arrival-newest is the
    // backfilled message. A receipt has to name the latter.
    assert_eq!(
        page[0].event_id, bridge,
        "display-newest is the bridge event"
    );
    let arrival_newest = page.iter().max_by_key(|row| row.id).expect("non-empty");
    assert_eq!(
        arrival_newest.event_id, message,
        "arrival-newest is the backfilled message"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// `events_precede` answers true only when every candidate is a held event that
/// precedes the anchor in both arrival order and `origin_ts` (issue #507).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn events_precede_requires_both_orders_and_known_events() {
    let store = common::migrated_store().await;
    let user = format!("@precede-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("upsert account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // Arrival order follows insertion order.
    let old = insert_message(&store, account_id, &room_id, 1_000, "old").await;
    // Arrived before the anchor but stamped after it.
    let early = insert_message(&store, account_id, &room_id, 2_500, "early").await;
    let anchor = insert_message(&store, account_id, &room_id, 2_000, "anchor").await;
    // Arrived after the anchor but stamped before it: a bridge backfill.
    let backfilled = insert_message(&store, account_id, &room_id, 1_500, "backfilled").await;
    let newer = insert_message(&store, account_id, &room_id, 3_000, "newer").await;
    // Paged in from history after the anchor, so its id is higher, but placed
    // below the anchor (#1612). A receipt that names one is stale (#1313).
    let paged = format!("$paged-{}:localhost", Uuid::new_v4());
    let anchor_position = store
        .positions_before(account_id, std::slice::from_ref(&anchor))
        .await
        .expect("positions")[&anchor];
    let row = store
        .upsert_event_outcome(
            &NewEvent {
                event_id: &paged,
                room_id: &room_id,
                account_id,
                sender: "@alice:localhost",
                origin_ts: 1_800,
                event_type: "m.room.message",
                content: Some(json!({ "msgtype": "m.text", "body": "paged" })),
                raw_event: json!({ "type": "m.room.message", "event_id": paged }),
                megolm_session_id: None,
                redacts: None,
                relates_to: None,
                decrypted_body_text: Some("paged"),
            },
            Some(anchor_position),
        )
        .await
        .expect("paged event");
    assert!(row.id > anchor_position + 1, "stored after the anchor");
    let unknown = format!("$missing-{}:localhost", Uuid::new_v4());

    let precede = |candidates: Vec<String>| {
        let store = &store;
        let room_id = &room_id;
        let anchor = &anchor;
        async move {
            store
                .events_precede(account_id, room_id, anchor, &candidates)
                .await
                .expect("events_precede")
        }
    };

    assert!(precede(vec![old.clone()]).await, "older on both orders");
    assert!(
        precede(vec![old.clone(), old.clone()]).await,
        "duplicates count once"
    );
    assert!(!precede(vec![newer.clone()]).await, "newer on both orders");
    assert!(!precede(vec![backfilled]).await, "older by origin_ts only");
    assert!(precede(vec![paged]).await, "older history paged in later");
    assert!(!precede(vec![early]).await, "older by arrival order only");
    assert!(
        !precede(vec![old.clone(), unknown.clone()]).await,
        "an unknown candidate"
    );
    assert!(!precede(vec![anchor.clone()]).await, "the anchor itself");
    assert!(!precede(vec![]).await, "no candidates");
    assert!(
        !store
            .events_precede(account_id, &room_id, &unknown, &[old])
            .await
            .expect("events_precede"),
        "an unknown anchor"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_bundled_preview_images_per_account() {
    let store = common::migrated_store().await;
    let owner = common::test_account(&store, "preview-owner").await;
    let other = common::test_account(&store, "preview-other").await;
    for (encrypted_key, legacy) in [
        (None, false),
        (None, true),
        (Some("matrix:image:encrypted"), false),
        (Some("beeper:image:encryption"), false),
        (Some("matrix:image:encrypted"), true),
        (Some("beeper:image:encryption"), true),
    ] {
        let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
        let mut preview = json!({"og:title":"Example"});
        preview[if legacy {
            "matched_url"
        } else {
            "matrix:matched_url"
        }] = json!("https://example.org");
        if let Some(key) = encrypted_key {
            preview[key] = json!({"url":mxc,"v":"v2"});
        } else {
            preview["og:image"] = json!(mxc);
        }
        let mut content = json!({"msgtype":"m.text","body":"https://example.org"});
        content[if legacy {
            "com.beeper.linkpreviews"
        } else {
            "m.url_previews"
        }] = {
            let mut cards = vec![json!({}); 32];
            cards.push(preview);
            json!(cards)
        };
        let event_id = insert_image_event(&store, owner, "!previews:localhost", content).await;
        assert_eq!(
            store
                .get_event_by_mxc_url(owner, &mxc)
                .await
                .unwrap()
                .unwrap()
                .event_id,
            event_id
        );
        assert!(store
            .get_event_by_mxc_url(other, &mxc)
            .await
            .unwrap()
            .is_none());
        let redaction_id = format!("$preview-redaction-{}", Uuid::new_v4());
        store
            .upsert_event(&NewEvent {
                event_id: &redaction_id,
                room_id: "!previews:localhost",
                account_id: owner,
                sender: "@alice:localhost",
                origin_ts: 1_700_000_000_500,
                event_type: "m.room.redaction",
                content: Some(json!({})),
                raw_event: json!({"type":"m.room.redaction", "redacts":event_id}),
                megolm_session_id: None,
                redacts: Some(&event_id),
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        assert!(store
            .get_event_by_mxc_url(owner, &mxc)
            .await
            .unwrap()
            .is_none());
        if legacy {
            let blocked = format!("mxc://example.org/{}", Uuid::new_v4().simple());
            insert_image_event(
                &store,
                owner,
                "!previews:localhost",
                json!({
                    "m.url_previews": [], "com.beeper.linkpreviews": [{"og:image":blocked}]
                }),
            )
            .await;
            assert!(store
                .get_event_by_mxc_url(owner, &blocked)
                .await
                .unwrap()
                .is_none());
        }
    }
}

/// ADR 0136 decision 2: a UTD's recorded reason is written only while the row
/// has no content and only when it changed, reads back through the timeline
/// projection, is hidden on a redacted row, and is cleared by the back-fill.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn utd_reason_is_recorded_read_and_cleared() {
    use axon_core::{UtdReason, UtdReasonKind};

    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let user = format!("@utdreason-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .expect("account")
        .account_id;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let insert_utd = |event_id: String, origin_ts: i64| {
        let store = store.clone();
        let room_id = room_id.clone();
        async move {
            store
                .upsert_event(&NewEvent {
                    event_id: &event_id,
                    room_id: &room_id,
                    account_id,
                    sender: "@alice:localhost",
                    origin_ts,
                    event_type: "m.room.encrypted",
                    content: None,
                    raw_event: json!({
                        "type": "m.room.encrypted",
                        "event_id": event_id,
                        "sender": "@alice:localhost",
                        "content": { "algorithm": "m.megolm.v1.aes-sha2", "session_id": "s" }
                    }),
                    megolm_session_id: Some("s"),
                    redacts: None,
                    relates_to: None,
                    decrypted_body_text: None,
                })
                .await
                .expect("insert UTD");
            event_id
        }
    };
    let utd = insert_utd(
        format!("$utd-{}:localhost", Uuid::new_v4()),
        1_700_000_000_000,
    )
    .await;

    let read = |event_id: String| {
        let store = store.clone();
        async move {
            store
                .get_event(account_id, &event_id)
                .await
                .expect("get event")
                .expect("event present")
                .utd_reason
        }
    };

    // The event ids the batch write changed.
    let record = |batch: Vec<(String, UtdReason)>| {
        let store = store.clone();
        let room_id = room_id.clone();
        async move {
            let mut refs = Vec::with_capacity(batch.len());
            for (event_id, reason) in &batch {
                let row = store
                    .get_event(account_id, event_id)
                    .await
                    .unwrap()
                    .unwrap();
                refs.push(UtdReasonUpdate {
                    id: row.id,
                    room_id: &room_id,
                    event_id,
                    reason,
                });
            }
            store
                .record_utd_reasons(account_id, &refs)
                .await
                .expect("record reasons")
        }
    };

    // A row stored before any attempt has no reason.
    assert_eq!(read(utd.clone()).await, None);

    let missing = UtdReason::new(UtdReasonKind::MissingKey);
    assert_eq!(
        record(vec![(utd.clone(), missing.clone())]).await,
        vec![utd.clone()]
    );
    assert_eq!(read(utd.clone()).await, Some(missing.clone()));
    // The same reason again writes nothing.
    assert!(record(vec![(utd.clone(), missing.clone())])
        .await
        .is_empty());
    assert!(record(Vec::new()).await.is_empty());
    // The room is matched too, as the back-fill does.
    let elsewhere = store
        .record_utd_reasons(
            account_id,
            &[UtdReasonUpdate {
                id: store.get_event(account_id, &utd).await.unwrap().unwrap().id,
                room_id: "!other:localhost",
                event_id: &utd,
                reason: &UtdReason::new(UtdReasonKind::Other),
            }],
        )
        .await
        .expect("record in another room");
    assert!(elsewhere.is_empty());
    assert_eq!(read(utd.clone()).await, Some(missing.clone()));

    // A withheld notice replaces it, detail included. In one batch, only the
    // row whose reason moved is written.
    let withheld = UtdReason::withheld("m.unverified");
    let other = insert_utd(
        format!("$utd3-{}:localhost", Uuid::new_v4()),
        1_700_000_000_050,
    )
    .await;
    assert_eq!(
        record(vec![(other.clone(), missing.clone())]).await,
        vec![other.clone()]
    );
    assert_eq!(
        record(vec![
            (utd.clone(), withheld.clone()),
            (other.clone(), missing.clone()),
        ])
        .await,
        vec![utd.clone()]
    );
    assert_eq!(read(other.clone()).await, Some(missing.clone()));
    assert_eq!(read(utd.clone()).await, Some(withheld.clone()));
    let timeline = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");
    assert_eq!(
        timeline
            .iter()
            .find(|r| r.event_id == utd)
            .expect("utd in timeline")
            .utd_reason,
        Some(withheld.clone())
    );

    // The back-fill clears it, and a late failed attempt cannot stamp a reason
    // on the decrypted row.
    store
        .update_decrypted_event(
            account_id,
            &utd,
            &json!({ "msgtype": "m.text", "body": "hi" }),
            "m.room.message",
            Some("hi"),
            None,
        )
        .await
        .expect("back-fill");
    assert_eq!(read(utd.clone()).await, None);
    assert!(record(vec![(utd.clone(), missing.clone())])
        .await
        .is_empty());
    let (columns_kind, columns_detail): (Option<String>, Option<String>) = {
        let row = sqlx_core::query::query(
            "SELECT utd_reason, utd_reason_detail FROM events \
             WHERE account_id = $1 AND event_id = $2",
        )
        .bind(account_id)
        .bind(&utd)
        .fetch_one(&pool)
        .await
        .expect("read columns");
        (
            row.try_get("utd_reason").expect("utd_reason"),
            row.try_get("utd_reason_detail").expect("utd_reason_detail"),
        )
    };
    assert_eq!((columns_kind, columns_detail), (None, None));

    // A redacted UTD reads without a reason.
    let redacted = insert_utd(
        format!("$utd2-{}:localhost", Uuid::new_v4()),
        1_700_000_000_100,
    )
    .await;
    record(vec![(redacted.clone(), withheld.clone())]).await;
    let redaction_id = format!("$red-{}:localhost", Uuid::new_v4());
    store
        .upsert_event(&NewEvent {
            event_id: &redaction_id,
            room_id: &room_id,
            account_id,
            sender: "@alice:localhost",
            origin_ts: 1_700_000_000_200,
            event_type: "m.room.redaction",
            content: Some(json!({})),
            raw_event: json!({ "type": "m.room.redaction", "redacts": redacted }),
            megolm_session_id: None,
            redacts: Some(&redacted),
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("insert redaction");
    assert_eq!(read(redacted.clone()).await, None);

    // The database refuses a kind outside the vocabulary.
    let bogus = sqlx_core::query::query(
        "UPDATE events SET utd_reason = 'bogus' WHERE account_id = $1 AND event_id = $2",
    )
    .bind(account_id)
    .bind(&redacted)
    .execute(&pool)
    .await;
    assert!(
        bogus.is_err(),
        "the CHECK constraint must refuse an unknown kind"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// ADR 0132 section 8: an image an edit added is found in the replacement's
/// `m.new_content`, in either spelling, for its own account only; the alias
/// counts only when the standard field is absent there, as on a send.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_event_by_mxc_url_finds_preview_images_added_by_an_edit() {
    let store = common::migrated_store().await;
    let owner = common::test_account(&store, "edit-preview-owner").await;
    let other = common::test_account(&store, "edit-preview-other").await;
    for (field, key, shadowed) in [
        ("m.url_previews", "og:image", false),
        ("com.beeper.linkpreviews", "beeper:image:encryption", false),
        ("com.beeper.linkpreviews", "og:image", true),
    ] {
        let mxc = format!("mxc://example.org/{}", Uuid::new_v4().simple());
        let mut card = json!({"matched_url": "https://example.org/"});
        card[key] = if key == "og:image" {
            json!(mxc)
        } else {
            json!({"url": mxc, "v": "v2"})
        };
        let mut new_content = json!({"msgtype": "m.text", "body": "https://example.org/"});
        new_content[field] = json!([card]);
        if shadowed {
            new_content["m.url_previews"] = json!([]);
        }
        let original = format!("$original-{}", Uuid::new_v4());
        let edit = format!("$edit-{}", Uuid::new_v4());
        let relation = json!({"rel_type": "m.replace", "event_id": original});
        for (event_id, content, relates_to) in [
            (&original, json!({"msgtype": "m.text", "body": "x"}), None),
            (
                &edit,
                json!({
                    "msgtype": "m.text",
                    "body": "* https://example.org/",
                    "m.url_previews": [],
                    "m.new_content": new_content,
                    "m.relates_to": relation,
                }),
                Some(relation.clone()),
            ),
        ] {
            store
                .upsert_event(&NewEvent {
                    event_id,
                    room_id: "!edit-previews:localhost",
                    account_id: owner,
                    sender: "@alice:localhost",
                    origin_ts: 1_700_000_000_000,
                    event_type: "m.room.message",
                    content: Some(content.clone()),
                    raw_event: json!({"type": "m.room.message", "content": content}),
                    megolm_session_id: None,
                    redacts: None,
                    relates_to,
                    decrypted_body_text: None,
                })
                .await
                .unwrap();
        }
        let found = store.get_event_by_mxc_url(owner, &mxc).await.unwrap();
        if shadowed {
            assert!(found.is_none(), "{field} {key}");
        } else {
            assert_eq!(found.unwrap().event_id, edit, "{field} {key}");
        }
        assert!(store
            .get_event_by_mxc_url(other, &mxc)
            .await
            .unwrap()
            .is_none());
    }
}

/// A backfilled row reports the arrival position it was given, on every path a
/// client reads one from, and keeps it (#1612). Its row id stays its own.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_backfilled_event_reports_its_arrival_position() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = common::test_account(&store, "position").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let ids = ["live", "older", "redaction"].map(|n| format!("${n}-{}:localhost", Uuid::new_v4()));
    let [live, older, redaction] = &ids;
    let event = |event_id, origin_ts| NewEvent {
        event_id,
        room_id: &room_id,
        account_id,
        sender: "@alice:localhost",
        origin_ts,
        event_type: "m.room.encrypted",
        content: None,
        raw_event: json!({ "type": "m.room.encrypted", "event_id": event_id }),
        megolm_session_id: None,
        redacts: None,
        relates_to: None,
        decrypted_body_text: None,
    };

    let first = store
        .upsert_event_outcome(&event(live, 2_000), None)
        .await
        .expect("live");
    assert_eq!(first.arrival_order, first.id);
    let at = first.id - 1;

    let placed = store
        .upsert_event_outcome(&event(older, 1_000), Some(at))
        .await
        .expect("backfilled");
    assert!(placed.created && placed.id > first.id);
    assert_eq!(placed.arrival_order, at);
    // Neither a live redelivery nor another walk moves it.
    for again in [None, Some(1)] {
        let repeat = store
            .upsert_event_outcome(&event(older, 1_000), again)
            .await
            .expect("repeat");
        assert_eq!((repeat.created, repeat.arrival_order), (false, at));
    }

    let before = store
        .positions_before(account_id, &ids)
        .await
        .expect("positions");
    assert_eq!(before.len(), 2);
    // Level with the backfilled event, so a long run of backfill does not sink.
    assert_eq!((before[live], before[older]), (at, at));
    assert_eq!(
        store
            .position_before_room(account_id, &room_id)
            .await
            .expect("position"),
        Some(at)
    );
    assert_eq!(
        store
            .position_before_room(account_id, "!empty:localhost")
            .await
            .expect("position"),
        None
    );

    // Decrypting it later reports the same position on the live frame.
    let decrypted = store
        .update_decrypted_event(
            account_id,
            older,
            &json!({ "msgtype": "m.text", "body": "hi" }),
            "m.room.message",
            Some("hi"),
            None,
        )
        .await
        .expect("decrypt");
    assert_eq!(decrypted, Some(at));

    // A redaction that backfill stored reports its position, not its row id.
    let mut masks = event(redaction, 1_500);
    masks.event_type = "m.room.redaction";
    masks.content = Some(json!({}));
    masks.raw_event = json!({ "type": "m.room.redaction", "redacts": older });
    masks.redacts = Some(older);
    store
        .upsert_event_outcome(&masks, Some(at))
        .await
        .expect("redaction");

    let rows = store
        .room_timeline(account_id, &room_id, None, 10)
        .await
        .expect("timeline");
    let read: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row.event_id.as_str(),
                row.arrival_order,
                row.redaction_arrival_order,
            )
        })
        .collect();
    assert_eq!(
        read,
        [
            (live.as_str(), first.id, None),
            (older.as_str(), at, Some(at))
        ]
    );

    common::cleanup_account(&pool, account_id).await;
}

/// The fallback receipt target is the last arrival, not the newest by
/// timestamp: a late event with an old stamp still counts as unread (ADR 0153).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn newest_arrival_follows_arrival_order_and_ignores_backfill() {
    let store = common::migrated_store().await;
    let account_id = common::test_account(&store, "newest").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let newest = || async {
        store
            .newest_arrival(account_id, &room_id)
            .await
            .expect("newest_arrival")
    };
    assert_eq!(newest().await, None);

    insert_message(&store, account_id, &room_id, 5_000, "newest by timestamp").await;
    let late = insert_message(&store, account_id, &room_id, 1_000, "late").await;
    assert_eq!(newest().await, Some(late.clone()));

    // Stored last, but placed before what was already there.
    insert_backfilled(&store, account_id, &room_id, 9_000).await;
    assert_eq!(newest().await, Some(late));
}

/// Store an event that backfill placed before everything already in the room.
async fn insert_backfilled(
    store: &axon_store::Store,
    account_id: Uuid,
    room_id: &str,
    origin_ts: i64,
) {
    let event_id = format!("$backfilled-{}:localhost", Uuid::new_v4());
    let event = NewEvent {
        event_id: &event_id,
        room_id,
        account_id,
        sender: "@alice:localhost",
        origin_ts,
        event_type: "m.room.message",
        content: Some(json!({ "msgtype": "m.text", "body": "old" })),
        raw_event: json!({ "type": "m.room.message", "event_id": event_id }),
        megolm_session_id: None,
        redacts: None,
        relates_to: None,
        decrypted_body_text: Some("old"),
    };
    store
        .upsert_event_outcome(&event, Some(1))
        .await
        .expect("backfilled");
}

/// More events than the window share its oldest timestamp, as a bridge that
/// stamps a whole import alike can produce. The last to arrive is kept whether
/// its row was written first or last: 200 rows picked in scan order cannot hold
/// both ends of 500, so one case fails if the window ignores arrival.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn newest_arrival_keeps_the_last_of_many_events_with_one_timestamp() {
    let store = common::migrated_store().await;
    let account_id = common::test_account(&store, "newest-tie").await;
    for live_row in [0, 499] {
        let room_id = format!("!room-{}:localhost", Uuid::new_v4());
        let mut live = None;
        for row in 0..500 {
            if row == live_row {
                live = Some(insert_message(&store, account_id, &room_id, 1_000, "live").await);
            } else {
                insert_backfilled(&store, account_id, &room_id, 1_000).await;
            }
        }
        let newest = store.newest_arrival(account_id, &room_id).await;
        assert_eq!(newest.expect("newest_arrival"), live, "row {live_row}");
    }
}
