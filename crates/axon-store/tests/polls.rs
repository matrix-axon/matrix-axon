//! DB-gated tests for reading polls (ADR 0155): which end closes a poll, whose
//! votes count, what an edit may change, and where poll events appear.
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store --test polls -- --ignored
//! ```

mod common;

use axon_core::poll;
use axon_store::{NewEvent, Poll, RoomStateUpsert, Store, TimelineCursor};
use common::{cleanup_account, insert_message, migrated_store, raw_pool, test_account};
use serde_json::{json, Value};
use uuid::Uuid;

const START: &str = "org.matrix.msc3381.poll.start";
const RESPONSE: &str = "org.matrix.msc3381.poll.response";
const END: &str = "org.matrix.msc3381.poll.end";
const CREATOR: &str = "@creator:localhost";
const BOB: &str = "@bob:localhost";
const CAROL: &str = "@carol:elsewhere";
const DISCLOSED: &str = "org.matrix.msc3381.poll.disclosed";
const UNDISCLOSED: &str = "org.matrix.msc3381.poll.undisclosed";

struct Room {
    store: Store,
    account: Uuid,
    /// The account's own Matrix user.
    me: String,
    id: String,
}

impl Room {
    async fn new(prefix: &str) -> Self {
        let store = migrated_store().await;
        let account = test_account(&store, prefix).await;
        let me = store
            .get_account(account)
            .await
            .unwrap()
            .expect("account")
            .user_id;
        Self {
            store,
            account,
            me,
            id: format!("!{}:localhost", Uuid::new_v4()),
        }
    }

    /// Store an event the way ingestion does.
    async fn send(&self, sender: &str, ts: i64, event_type: &str, content: Value) -> String {
        self.send_in(&self.id, sender, ts, event_type, content)
            .await
    }

    async fn send_in(
        &self,
        room_id: &str,
        sender: &str,
        ts: i64,
        event_type: &str,
        content: Value,
    ) -> String {
        let event_id = format!("${}", Uuid::new_v4());
        let encrypted = event_type == "m.room.encrypted";
        let text = poll::is_start(event_type)
            .then(|| poll::start_text(&content))
            .flatten();
        self.store
            .upsert_event(&NewEvent {
                event_id: &event_id,
                room_id,
                account_id: self.account,
                sender,
                origin_ts: ts,
                event_type,
                content: (!encrypted).then(|| content.clone()),
                raw_event: json!({ "type": event_type, "content": content }),
                megolm_session_id: None,
                redacts: content.get("redacts").and_then(Value::as_str),
                relates_to: (!encrypted)
                    .then(|| content.get("m.relates_to").cloned())
                    .flatten(),
                decrypted_body_text: text.as_deref(),
            })
            .await
            .expect("insert event");
        event_id
    }

    async fn vote(&self, sender: &str, ts: i64, start: &str, answers: &[&str]) -> String {
        self.send(sender, ts, RESPONSE, response(start, answers))
            .await
    }

    async fn end(&self, sender: &str, ts: i64, start: &str) -> String {
        self.send(sender, ts, END, end(start)).await
    }

    async fn edit(&self, sender: &str, ts: i64, start: &str, new_content: Value) -> String {
        self.send(
            sender,
            ts,
            START,
            json!({
                "m.new_content": new_content,
                "m.relates_to": { "rel_type": "m.replace", "event_id": start },
            }),
        )
        .await
    }

    async fn redact(&self, sender: &str, ts: i64, target: &str) -> String {
        self.send(sender, ts, "m.room.redaction", json!({ "redacts": target }))
            .await
    }

    async fn power(&self, ts: i64, users: Value) {
        self.store
            .upsert_room_state(&RoomStateUpsert {
                account_id: self.account,
                room_id: &self.id,
                event_type: "m.room.power_levels",
                state_key: "",
                event_id: &format!("${}", Uuid::new_v4()),
                sender: CREATOR,
                origin_ts: ts,
                content: Some(json!({ "users": users })),
            })
            .await
            .expect("power levels");
    }

    async fn poll(&self, start: &str) -> Poll {
        self.store
            .poll(self.account, start)
            .await
            .expect("read poll")
            .expect("a poll")
    }

    async fn timeline(&self) -> Vec<axon_store::TimelineRow> {
        self.store
            .room_timeline(self.account, &self.id, None, 100)
            .await
            .expect("timeline")
    }

    async fn affected(&self, event_id: &str) -> Vec<String> {
        self.store
            .polls_affected_by(self.account, &[event_id.to_owned()])
            .await
            .expect("affected polls")
            .into_iter()
            .map(|poll| poll.event_id)
            .collect()
    }

    async fn cleanup(self) {
        cleanup_account(&raw_pool().await, self.account).await;
    }
}

fn start(kind: &str, max_selections: u64) -> Value {
    start_with(kind, max_selections, &[("a", "Soup"), ("b", "Salad")])
}

fn start_with(kind: &str, max_selections: u64, answers: &[(&str, &str)]) -> Value {
    let answers: Vec<Value> = answers
        .iter()
        .map(|(id, text)| json!({ "id": id, "org.matrix.msc1767.text": text }))
        .collect();
    json!({
        START: {
            "kind": kind,
            "max_selections": max_selections,
            "question": { "org.matrix.msc1767.text": "Lunch?" },
            "answers": answers,
        },
    })
}

fn response(start: &str, answers: &[&str]) -> Value {
    json!({
        RESPONSE: { "answers": answers },
        "m.relates_to": { "rel_type": "m.reference", "event_id": start },
    })
}

fn end(start: &str) -> Value {
    json!({
        END: {},
        "body": "Salad won by a landslide",
        "m.relates_to": { "rel_type": "m.reference", "event_id": start },
    })
}

fn counts(poll: &Poll) -> Vec<Option<u64>> {
    poll.answers.iter().map(|answer| answer.count).collect()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn each_senders_latest_vote_counts_once() {
    let room = Room::new("poll-votes").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    // Stored out of order: the latest is picked by `origin_ts`, not arrival.
    room.vote(BOB, 130, &poll, &["b"]).await;
    room.vote(BOB, 120, &poll, &["a"]).await;
    // Equal timestamps: the later row wins.
    room.vote(CAROL, 120, &poll, &["a"]).await;
    room.vote(CAROL, 120, &poll, &["b"]).await;
    room.vote(&room.me, 120, &poll, &["a"]).await;

    let read = room.poll(&poll).await;
    assert_eq!(counts(&read), [Some(1), Some(2)]);
    assert_eq!(read.voter_count, 3);
    assert_eq!(read.my_answers, ["a"]);
    assert_eq!(
        read.answers[1].voters.as_deref(),
        Some([BOB.to_owned(), CAROL.to_owned()].as_slice())
    );
    assert_eq!((read.closed_at, &read.end_event_id), (None, &None));

    // A spoiled vote does not bring back the earlier one, and an empty one
    // withdraws it.
    room.vote(BOB, 140, &poll, &["nope"]).await;
    room.vote(CAROL, 140, &poll, &[]).await;
    let read = room.poll(&poll).await;
    assert_eq!(counts(&read), [Some(1), Some(0)]);
    assert_eq!(read.voter_count, 1);
    // A redacted one does: it is as if it was never sent.
    let spoiled = room.vote(BOB, 150, &poll, &["a"]).await;
    room.redact(BOB, 151, &spoiled).await;
    assert_eq!(room.poll(&poll).await.voter_count, 1);
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_vote_after_the_close_leaves_the_earlier_one() {
    let room = Room::new("poll-late").await;
    let poll = room.send(CREATOR, 100, START, start(UNDISCLOSED, 1)).await;
    room.vote(BOB, 110, &poll, &["a"]).await;
    room.vote(BOB, 130, &poll, &["b"]).await;
    room.vote(CAROL, 120, &poll, &["b"]).await;

    let open = room.poll(&poll).await;
    assert_eq!(counts(&open), [None, None], "hidden while open");
    assert_eq!(open.voter_count, 2);
    assert!(open.answers.iter().all(|answer| answer.voters.is_none()));

    let first = room.end(CREATOR, 120, &poll).await;
    room.end(CREATOR, 140, &poll).await;
    let closed = room.poll(&poll).await;
    assert_eq!(closed.closed_at, Some(120));
    assert_eq!(closed.end_event_id.as_deref(), Some(first.as_str()));
    assert_eq!(
        counts(&closed),
        [Some(1), Some(1)],
        "a vote at the closing time counts, and Bob keeps the first"
    );
    assert!(
        closed.answers.iter().all(|answer| answer.voters.is_none()),
        "an undisclosed poll never names voters"
    );

    room.redact(CREATOR, 150, &first).await;
    assert_eq!(room.poll(&poll).await.closed_at, Some(140));
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_creator_or_a_moderator_can_close_a_poll() {
    let room = Room::new("poll-close").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    // Bob is on the creator's homeserver, which is enough to redact but not to
    // close a poll.
    let end = room.end(BOB, 110, &poll).await;
    assert_eq!(room.poll(&poll).await.closed_at, None);
    assert_eq!(
        room.store
            .polls_ended_by_others(room.account, &room.id)
            .await
            .unwrap()
            .len(),
        1
    );

    room.power(200, json!({ BOB: 50 })).await;
    let closed = room.poll(&poll).await;
    assert_eq!(closed.end_event_id.as_deref(), Some(end.as_str()));

    // Current power levels decide, so a demotion opens it again.
    room.power(300, json!({ BOB: 49 })).await;
    assert_eq!(room.poll(&poll).await.closed_at, None);
    room.cleanup().await;
}

/// An account may end a poll exactly when its end would close it, and reads the
/// counts to do so even while the poll hides them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_account_may_end_the_polls_its_end_would_close() {
    let room = Room::new("poll-may-end").await;
    let own = room.send(&room.me, 100, START, start(UNDISCLOSED, 1)).await;
    let other = room.send(CREATOR, 100, START, start(UNDISCLOSED, 1)).await;
    room.vote(BOB, 110, &own, &["b"]).await;
    let to_end = |id: &str| {
        let (store, account, id) = (room.store.clone(), room.account, id.to_owned());
        async move { store.poll_to_end(account, &id).await.unwrap() }
    };
    let read = to_end(&own).await.expect("poll");
    assert!(read.may_end, "the creator");
    assert_eq!(counts(&read.poll), [Some(0), Some(1)]);
    assert!(read.poll.answers.iter().all(|a| a.voters.is_none()));
    assert_eq!(counts(&room.poll(&own).await), [None, None]);

    for (ts, power, may_end) in [(200, 49, false), (300, 50, true)] {
        assert!(!to_end(&other).await.expect("poll").may_end);
        room.power(ts, json!({ &room.me: power })).await;
        assert_eq!(to_end(&other).await.expect("poll").may_end, may_end);
    }
    room.end(&room.me, 400, &other).await;
    assert_eq!(room.poll(&other).await.closed_at, Some(400));

    room.redact(&room.me, 500, &own).await;
    assert!(to_end(&own).await.is_none());
    room.cleanup().await;
}

/// Past the cap, the polls with the newest ends are the ones named.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_room_with_too_many_polls_ended_by_others_names_the_newest() {
    let room = Room::new("poll-cap").await;
    // The oldest poll has the newest end, and one poll has two.
    let pool = raw_pool().await;
    for (id, sender, kind, ts, relation) in [
        ("$s' || n || '", CREATOR, START, "n", "NULL"),
        (
            "$e' || n || '",
            BOB,
            END,
            "5000 - n",
            "jsonb_build_object('rel_type', 'm.reference', 'event_id', '$s' || n)",
        ),
        (
            "$again' || n || '",
            BOB,
            END,
            "CASE n WHEN 2 THEN 9000 ELSE 1 END",
            "jsonb_build_object('rel_type', 'm.reference', 'event_id', '$s' || n)",
        ),
    ] {
        sqlx_core::query::query(&format!(
            "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, content, relates_to) \
             SELECT $1, '{id}', $2, '{sender}', {ts}, '{kind}', '{{}}', '{{}}', {relation} \
             FROM generate_series(1, 1002) n"
        ))
        .bind(room.account)
        .bind(&room.id)
        .execute(&pool)
        .await
        .unwrap();
    }
    let named: Vec<String> = room
        .store
        .polls_ended_by_others(room.account, &room.id)
        .await
        .unwrap()
        .into_iter()
        .map(|poll| poll.event_id)
        .collect();
    assert_eq!(named.len(), 1000);
    assert_eq!(named[..3], ["$s2", "$s1", "$s3"]);
    assert_eq!(named[999], "$s1000", "the two oldest ends are left out");
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn votes_and_ends_from_another_room_do_not_count() {
    let room = Room::new("poll-rooms").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let other = "!other:localhost";
    room.send_in(other, BOB, 110, RESPONSE, response(&poll, &["a"]))
        .await;
    room.send_in(other, CREATOR, 120, END, end(&poll)).await;
    let read = room.poll(&poll).await;
    assert_eq!((read.voter_count, read.closed_at), (0, None));
    let rows = room
        .store
        .room_timeline(room.account, other, None, 10)
        .await
        .unwrap();
    assert!(rows[0].poll.is_none(), "the end is in the wrong room");
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn votes_count_against_the_latest_whole_edit() {
    let room = Room::new("poll-edit").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    room.vote(BOB, 110, &poll, &["a"]).await;
    room.vote(CAROL, 110, &poll, &["b"]).await;
    let edited = start_with(DISCLOSED, 1, &[("b", "Bread"), ("c", "Cake")]);
    room.edit(CREATOR, 120, &poll, edited).await;
    // Newer, but none of these may replace the poll.
    room.edit(
        CREATOR,
        130,
        &poll,
        json!({ "org.matrix.msc1767.text": "Hi" }),
    )
    .await;
    room.edit(BOB, 140, &poll, start(DISCLOSED, 1)).await;

    let read = room.poll(&poll).await;
    assert_eq!(read.answers[0].text, "Bread");
    assert_eq!(counts(&read), [Some(1), Some(0)], "Bob's answer is gone");

    let row = &room.timeline().await[0];
    assert_eq!(row.edit_count, 1);
    assert_eq!(
        row.decrypted_body_text.as_deref(),
        Some("Lunch?\n1. Bread\n2. Cake"),
        "the text and the poll come from the same edit"
    );
    assert_eq!(row.poll.as_ref().unwrap().answers[0].text, "Bread");
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_poll_that_was_ever_undisclosed_stays_undisclosed() {
    let room = Room::new("poll-kind").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    room.vote(BOB, 105, &poll, &["a"]).await;
    // Someone else's edit, or one that is no poll, changes nothing.
    room.edit(BOB, 106, &poll, start(UNDISCLOSED, 1)).await;
    room.edit(
        CREATOR,
        107,
        &poll,
        json!({ START: { "kind": UNDISCLOSED } }),
    )
    .await;
    assert!(room.poll(&poll).await.disclosed);

    let hidden = room.edit(CREATOR, 110, &poll, start(UNDISCLOSED, 1)).await;
    room.edit(CREATOR, 120, &poll, start(DISCLOSED, 1)).await;
    assert!(!room.poll(&poll).await.disclosed);
    room.redact(CREATOR, 130, &hidden).await;
    let read = room.poll(&poll).await;
    assert!(!read.disclosed, "the redacted edit still counts here");
    assert!(read
        .answers
        .iter()
        .all(|a| a.count.is_none() && a.voters.is_none()));
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_redacted_start_leaves_no_poll_anywhere() {
    let room = Room::new("poll-redacted").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    room.end(CREATOR, 110, &poll).await;
    let rows = room.timeline().await;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.poll.is_some()));

    let redaction = room.redact(CREATOR, 120, &poll).await;
    assert!(room.timeline().await.iter().all(|row| row.poll.is_none()));
    assert_eq!(room.store.poll(room.account, &poll).await.unwrap(), None);
    assert_eq!(room.affected(&redaction).await, [poll]);
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn undecryptable_references_are_counted_until_the_close() {
    let room = Room::new("poll-utd").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let sealed = |rel_type: &str| {
        json!({
            "algorithm": "m.megolm.v1.aes-sha2",
            "m.relates_to": { "rel_type": rel_type, "event_id": poll },
        })
    };
    let utd = room
        .send(BOB, 110, "m.room.encrypted", sealed("m.reference"))
        .await;
    room.send(BOB, 111, "m.room.encrypted", sealed("m.thread"))
        .await;
    let gone = room
        .send(BOB, 112, "m.room.encrypted", sealed("m.reference"))
        .await;
    room.redact(BOB, 113, &gone).await;
    room.send(BOB, 130, "m.room.encrypted", sealed("m.reference"))
        .await;
    assert_eq!(room.poll(&poll).await.undecryptable_count, 2);
    room.end(CREATOR, 120, &poll).await;
    assert_eq!(room.poll(&poll).await.undecryptable_count, 1);
    assert_eq!(room.affected(&utd).await, std::slice::from_ref(&poll));

    // It decrypts into something that is not a vote, and that no longer names
    // the poll. The count changed all the same.
    room.store
        .update_decrypted_event(
            room.account,
            &utd,
            &json!({ "body": "hi" }),
            "m.room.message",
            Some("hi"),
            None,
        )
        .await
        .unwrap();
    assert_eq!(room.poll(&poll).await.undecryptable_count, 0);
    assert_eq!(room.affected(&utd).await, [poll]);
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn affected_polls_are_named_for_votes_ends_edits_and_their_redactions() {
    let room = Room::new("poll-affected").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let vote = room.vote(BOB, 110, &poll, &["a"]).await;
    let redaction = room.redact(BOB, 111, &vote).await;
    let end = room.end(CREATOR, 120, &poll).await;
    let edit = room.edit(CREATOR, 130, &poll, start(DISCLOSED, 1)).await;
    for event in [&poll, &vote, &redaction, &end, &edit] {
        assert_eq!(
            room.affected(event).await,
            std::slice::from_ref(&poll),
            "{event}"
        );
    }
    let message = insert_message(&room.store, room.account, &room.id, 140, "hi").await;
    let unrelated = room.redact(BOB, 141, &message).await;
    let reaction = room
        .send(
            BOB,
            142,
            "m.reaction",
            json!({ "m.relates_to": { "rel_type": "m.annotation", "event_id": poll, "key": "x" } }),
        )
        .await;
    for event in [&message, &unrelated, &reaction] {
        assert!(room.affected(event).await.is_empty(), "{event}");
    }
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn votes_have_no_row_preview_or_search_document() {
    let room = Room::new("poll-strip").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let vote = room.vote(BOB, 110, &poll, &["a"]).await;
    let end = room.end(CREATOR, 120, &poll).await;
    // A vote stored with text by an earlier version is still left out.
    sqlx_core::query::query("UPDATE events SET decrypted_body_text = 'x' WHERE event_id = $1")
        .bind(&vote)
        .execute(&raw_pool().await)
        .await
        .unwrap();

    let ids: Vec<String> = room
        .timeline()
        .await
        .into_iter()
        .map(|r| r.event_id)
        .collect();
    assert_eq!(ids, [end, poll.clone()]);

    let previews = room
        .store
        .room_previews(&[(room.account, room.id.clone())])
        .await
        .unwrap();
    assert_eq!(previews[0].event_id, poll);
    assert_eq!(previews[0].body, "Lunch?\n1. Soup\n2. Salad");

    let mut after = 0;
    let mut indexed = Vec::new();
    loop {
        let batch = room.store.events_for_index(after, 500).await.unwrap();
        let Some(last) = batch.last() else { break };
        after = last.id;
        indexed.extend(
            batch
                .into_iter()
                .filter(|event| event.account_id == room.account)
                .map(|event| event.event_id),
        );
    }
    assert_eq!(indexed, [poll]);
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_of_an_end_is_ignored() {
    let room = Room::new("poll-end-edit").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let end = room.end(CREATOR, 110, &poll).await;
    room.send(
        CREATOR,
        120,
        END,
        json!({
            "m.new_content": { "body": "Soup won" },
            "m.relates_to": { "rel_type": "m.replace", "event_id": end },
        }),
    )
    .await;
    let row = room
        .store
        .get_event(room.account, &end)
        .await
        .unwrap()
        .unwrap();
    assert!(!row.edited);
    assert_eq!(row.decrypted_body_text, None);
    assert_eq!(row.poll.unwrap().event_id, poll);
    let linked = room
        .store
        .linked_event(room.account, &end)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(linked.timeline.decrypted_body_text, None);
    assert!(linked.timeline.poll.is_some());
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_end_of_a_threaded_poll_is_in_its_thread() {
    let room = Room::new("poll-thread").await;
    let root = insert_message(&room.store, room.account, &room.id, 90, "root").await;
    let in_thread = |mut content: Value| {
        content["m.relates_to"] = json!({ "rel_type": "m.thread", "event_id": root });
        content
    };
    let poll = room
        .send(CREATOR, 100, START, in_thread(start(DISCLOSED, 1)))
        .await;
    room.vote(BOB, 105, &poll, &["a"]).await;
    let end = room.end(CREATOR, 110, &poll).await;
    let reply = room
        .send(
            BOB,
            120,
            "m.room.message",
            in_thread(json!({ "body": "r" })),
        )
        .await;
    // A poll outside the thread, whose end must stay out of it.
    let outside = room.send(CREATOR, 130, START, start(DISCLOSED, 1)).await;
    room.end(CREATOR, 140, &outside).await;

    let mut before: Option<TimelineCursor> = None;
    let mut ids = Vec::new();
    loop {
        let page = room
            .store
            .thread_timeline(room.account, &room.id, &root, before, 1)
            .await
            .unwrap();
        let Some(row) = page.first() else { break };
        if row.event_id == end {
            let poll = row.poll.as_ref().expect("the end's poll");
            assert_eq!(poll.thread_root.as_deref(), Some(root.as_str()));
        }
        before = Some(row.cursor());
        ids.push(row.event_id.clone());
    }
    assert_eq!(ids, [reply.clone(), end, poll]);

    let threads = room
        .store
        .room_threads(room.account, &room.id)
        .await
        .unwrap();
    assert_eq!(threads[0].reply_count, 2, "the end is not a reply");
    assert_eq!(threads[0].latest_reply_event_id, Some(reply));
    room.cleanup().await;
}

/// A moderator's redaction can be stored before the power levels that prove it.
/// The write that proves it names the event, so its poll can be announced.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_power_level_write_names_the_poll_events_it_proves_redacted() {
    let room = Room::new("poll-proof").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let vote = room.vote(BOB, 110, &poll, &["a"]).await;
    let message = insert_message(&room.store, room.account, &room.id, 111, "hi").await;
    let moderator = "@mod:elsewhere";
    room.redact(moderator, 120, &vote).await;
    room.redact(moderator, 121, &message).await;
    assert_eq!(room.poll(&poll).await.voter_count, 1);

    let power = |event_id| RoomStateUpsert {
        account_id: room.account,
        room_id: &room.id,
        event_type: "m.room.power_levels",
        state_key: "",
        event_id,
        sender: CREATOR,
        origin_ts: 130,
        content: Some(json!({ "users": { moderator: 50 } })),
    };
    for (event_id, expected) in [("$power", vec![vote.clone()]), ("$again", vec![])] {
        let changes = room
            .store
            .upsert_room_state_with_redaction_and_purge(
                &power(event_id),
                None,
                axon_store::RoomStateRedaction::Unknown,
                false,
            )
            .await
            .unwrap();
        assert_eq!(changes.redacted_poll_events, expected, "{event_id}");
    }
    assert_eq!(room.poll(&poll).await.voter_count, 0);
    assert_eq!(room.affected(&vote).await, [poll]);
    room.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_read_for_indexing_has_the_text_and_no_tally() {
    let room = Room::new("poll-index").await;
    let poll = room.send(CREATOR, 100, START, start(DISCLOSED, 1)).await;
    let read = room
        .store
        .get_event_without_poll(room.account, &poll)
        .await
        .unwrap()
        .unwrap();
    assert!(read.decrypted_body_text.is_some());
    assert!(read.poll.is_none());
    room.cleanup().await;
}

/// The poll reads stay on their partial indexes, with other scans made
/// unattractive so a tiny test table does not decide the plan.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn poll_indexes_match_their_queries() {
    migrated_store().await;
    let pool = raw_pool().await;
    let mut tx = pool.begin().await.unwrap();
    sqlx_core::query::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    for (index, sql) in [
        (
            "events_poll_end_idx",
            "SELECT id FROM events WHERE account_id = $1 AND room_id = $2 \
             AND event_type IN ('org.matrix.msc3381.poll.end', 'm.poll.end') \
             ORDER BY origin_ts DESC, id DESC LIMIT 5",
        ),
        (
            "events_utd_reference_idx",
            "SELECT count(*) FROM events u WHERE u.account_id = $1 AND u.content IS NULL \
             AND u.event_type = 'm.room.encrypted' \
             AND u.raw_event->'content'->'m.relates_to'->>'rel_type' = 'm.reference' \
             AND octet_length(u.raw_event->'content'->'m.relates_to'->>'event_id') <= 255 \
             AND u.raw_event->'content'->'m.relates_to'->>'event_id' = $2",
        ),
    ] {
        let plan: Vec<(String,)> = sqlx_core::query_as::query_as(&format!("EXPLAIN {sql}"))
            .bind(Uuid::new_v4())
            .bind("x")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let plan: Vec<String> = plan.into_iter().map(|(line,)| line).collect();
        assert!(
            plan.join("\n").contains(index),
            "{index}:\n{}",
            plan.join("\n")
        );
    }
}

/// `20261228190100_poll_text.sql` gives rows stored before it the text ingestion
/// gives new ones, takes it from ends, and moves the rooms to match.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn poll_text_migration_matches_ingestion() {
    let room = Room::new("poll-migration").await;
    let pool = raw_pool().await;
    let mut many = start(DISCLOSED, 1);
    many[START]["answers"] = (0..25)
        .map(|n| json!({ "id": format!("a{}", n / 2), "org.matrix.msc1767.text": format!("t{n}") }))
        .chain([
            json!({ "id": 7, "org.matrix.msc1767.text": "x" }),
            json!("junk"),
        ])
        .chain((0..15).map(|n| json!({ "id": format!("z{n}"), "org.matrix.msc1767.text": "z" })))
        .collect();
    let mut own_text = start(DISCLOSED, 1);
    own_text["org.matrix.msc1767.text"] = json!("In my own words");
    let mut blank_text = start(DISCLOSED, 1);
    blank_text["org.matrix.msc1767.text"] = json!(" \n");
    let mut no_answers = start(DISCLOSED, 1);
    no_answers[START]["answers"] = json!([{ "id": "" }]);
    let stable = json!({
        "m.poll": {
            "question": { "m.text": [{ "body": "<b>Q</b>", "mimetype": "text/html" }, { "body": "Q" }] },
            "answers": [{ "m.id": "1", "m.text": [{ "body": "One", "mimetype": "text/plain" }] }],
        },
    });
    let edit = |new_content: &Value| {
        json!({
            "org.matrix.msc1767.text": "* edited",
            "m.new_content": new_content,
            "m.relates_to": { "rel_type": "m.replace", "event_id": "$x" },
        })
    };
    let broken = json!({ "org.matrix.msc1767.text": "line one\nline two", START: 3 });
    let cases = [
        (START, start(DISCLOSED, 1)),
        (START, many),
        (START, own_text),
        (START, blank_text.clone()),
        (START, no_answers.clone()),
        (START, broken.clone()),
        (START, json!({})),
        ("m.poll.start", stable.clone()),
        (START, edit(&start(DISCLOSED, 1))),
        (START, edit(&blank_text)),
        (START, edit(&no_answers)),
        (START, edit(&broken)),
        ("m.poll.start", edit(&stable)),
    ];
    let mut expected = Vec::new();
    for (ts, (event_type, content)) in (100..).zip(&cases) {
        let id = room.send(CREATOR, ts, event_type, content.clone()).await;
        expected.push((id, poll::start_text(content)));
    }
    assert!(expected[1].1.as_ref().unwrap().contains("\n20. "));
    let end_id = room.end(CREATOR, 500, "$x").await;
    expected.push((end_id.clone(), None));
    // As an earlier version left them: starts without text, the end with some.
    sqlx_core::query::query(
        "UPDATE events SET decrypted_body_text = CASE WHEN event_id = $2 THEN 'Fake' END \
         WHERE account_id = $1",
    )
    .bind(room.account)
    .bind(&end_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx_core::query::query(
        "UPDATE room_summaries SET last_event_id = $2, last_activity_ts = 500, \
         last_event_row_id = (SELECT id FROM events WHERE event_id = $2), \
         last_activity_is_content = true WHERE account_id = $1",
    )
    .bind(room.account)
    .bind(&end_id)
    .execute(&pool)
    .await
    .unwrap();
    // A room whose newest event was the poll already: only the flag is wrong.
    let quiet = "!quiet:localhost";
    let only = room
        .send_in(quiet, CREATOR, 600, START, start(DISCLOSED, 1))
        .await;
    for sql in [
        "UPDATE events SET decrypted_body_text = NULL WHERE account_id = $1 AND room_id = $2",
        "UPDATE room_summaries SET last_activity_is_content = false \
         WHERE account_id = $1 AND room_id = $2",
    ] {
        sqlx_core::query::query(sql)
            .bind(room.account)
            .bind(quiet)
            .execute(&pool)
            .await
            .unwrap();
    }
    let queued = room.store.search_outbox_high_water().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    sqlx_core::raw_sql::raw_sql(include_str!("../migrations/20261228190100_poll_text.sql"))
        .execute(&mut *tx)
        .await
        .expect("run the migration again");
    tx.commit().await.unwrap();

    for (id, text) in &expected {
        let (stored,): (Option<String>,) = sqlx_core::query_as::query_as(
            "SELECT decrypted_body_text FROM events WHERE account_id = $1 AND event_id = $2",
        )
        .bind(room.account)
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(&stored, text);
    }
    let outbox = room.store.drain_search_outbox(queued, 1000).await.unwrap();
    assert!(outbox.iter().any(|entry| entry.event_id == end_id));
    let newest_with_text = expected.iter().rfind(|(_, text)| text.is_some()).unwrap();
    for (room_id, newest) in [(room.id.as_str(), &newest_with_text.0), (quiet, &only)] {
        let (last, is_content): (String, bool) = sqlx_core::query_as::query_as(
            "SELECT last_event_id, last_activity_is_content FROM room_summaries \
             WHERE account_id = $1 AND room_id = $2",
        )
        .bind(room.account)
        .bind(room_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((&last, is_content), (newest, true), "{room_id}");
    }
    room.cleanup().await;
}
