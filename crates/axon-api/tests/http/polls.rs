//! Polls (ADR 0155) as clients read them: `poll` on timeline and linked events,
//! and `GET …/events/{event_id}/poll`; and as they send them. The counting rules
//! are pinned in `axon-store`'s `polls` tests, and the content sent in
//! `axon-core`'s `poll`.
use super::*;
use common::{Call, Outcome};

const START: &str = "org.matrix.msc3381.poll.start";

/// Store a poll with one vote for its first answer, and return its start event.
async fn insert_poll(store: &Store, account_id: Uuid, room: &str, kind: &str) -> String {
    let start = insert_relation(
        store,
        account_id,
        room,
        "@alice:localhost",
        1_000,
        START,
        json!({
            START: {
                "kind": kind,
                "question": {"org.matrix.msc1767.text": "Lunch?"},
                "answers": [
                    {"id": "a", "org.matrix.msc1767.text": "Soup"},
                    {"id": "b", "org.matrix.msc1767.text": "Salad"},
                ],
            },
        }),
        Value::Null,
    )
    .await;
    insert_relation(
        store,
        account_id,
        room,
        "@bob:localhost",
        2_000,
        "org.matrix.msc3381.poll.response",
        json!({"org.matrix.msc3381.poll.response": {"answers": ["a"]}}),
        json!({"rel_type": "m.reference", "event_id": start}),
    )
    .await;
    start
}

async fn account(store: &Store) -> Uuid {
    store
        .upsert_account(
            &format!("@polls-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_poll_is_on_its_events_and_the_detail_read_names_voters() {
    let store = store().await;
    let account_id = account(&store).await;
    let room = format!("!polls-{}:localhost", Uuid::new_v4());
    let start = insert_poll(
        &store,
        account_id,
        &room,
        "org.matrix.msc3381.poll.disclosed",
    )
    .await;
    let message = insert_message(&store, account_id, &room, 3_000, "hello").await;
    let app = read_app(store.clone());

    let expected = json!({
        "event_id": start,
        "question": "Lunch?",
        "answers": [
            {"id": "a", "text": "Soup", "count": 1},
            {"id": "b", "text": "Salad", "count": 0},
        ],
        "kind": "disclosed",
        "max_selections": 1,
        "my_answers": [],
        "voter_count": 1,
        "undecryptable_count": 0,
    });
    let events = format!("/v1/accounts/{account_id}/events");
    let (status, body) = get(&app, &format!("{events}/{start}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["poll"], expected);
    let (_, body) = get(&app, &format!("{events}/{message}")).await;
    assert!(body["data"].get("poll").is_none(), "{body}");
    let (_, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/rooms/{room}/events/{start}"),
    )
    .await;
    assert_eq!(body["data"]["poll"], expected, "on a link card too");

    let (status, body) = get(&app, &format!("{events}/{start}/poll")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["answers"],
        json!([
            {"id": "a", "text": "Soup", "count": 1, "voters": ["@bob:localhost"]},
            {"id": "b", "text": "Salad", "count": 0, "voters": []},
        ])
    );

    // The end carries the same poll, closed.
    let end = insert_relation(
        &store,
        account_id,
        &room,
        "@alice:localhost",
        4_000,
        "org.matrix.msc3381.poll.end",
        json!({}),
        json!({"rel_type": "m.reference", "event_id": start}),
    )
    .await;
    let (_, body) = get(&app, &format!("{events}/{end}")).await;
    let poll = &body["data"]["poll"];
    assert_eq!(poll["event_id"], start.as_str());
    assert_eq!(poll["end_event_id"], end.as_str());
    assert_eq!(poll["closed_at"], 4_000);

    for not_a_poll in [end.as_str(), message.as_str(), "$unknown"] {
        let (status, body) = get(&app, &format!("{events}/{not_a_poll}/poll")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    insert_redaction(&store, account_id, &room, 5_000, &start).await;
    let (status, _) = get(&app, &format!("{events}/{start}/poll")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_open_undisclosed_poll_sends_no_counts_or_voters() {
    let store = store().await;
    let account_id = account(&store).await;
    let room = format!("!polls-{}:localhost", Uuid::new_v4());
    let start = insert_poll(
        &store,
        account_id,
        &room,
        "org.matrix.msc3381.poll.undisclosed",
    )
    .await;
    let app = read_app(store);
    let (status, body) = get(
        &app,
        &format!("/v1/accounts/{account_id}/events/{start}/poll"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["kind"], "undisclosed");
    assert_eq!(body["data"]["voter_count"], 1);
    assert_eq!(
        body["data"]["answers"],
        json!([{"id": "a", "text": "Soup"}, {"id": "b", "text": "Salad"}])
    );
}

/// An account with a room and a sender that answers `outcome`.
struct Sending {
    store: Store,
    account_id: Uuid,
    me: String,
    room: String,
    sender: Arc<StubSender>,
    app: axum::Router,
}

impl Sending {
    async fn new() -> Self {
        let store = store().await;
        let account_id = account(&store).await;
        let me = store.get_account(account_id).await.unwrap().unwrap();
        let sender = Arc::new(StubSender::ok("$sent"));
        Self {
            app: axon_api::router(sender_state(store.clone(), sender.clone())),
            store,
            account_id,
            me: me.user_id,
            room: format!("!polls-{}:localhost", Uuid::new_v4()),
            sender,
        }
    }

    /// The same account and room, whose sends end as `outcome`.
    fn failing(&self, outcome: Outcome) -> axum::Router {
        let sender = Arc::new(StubSender::failing(outcome));
        axon_api::router(sender_state(self.store.clone(), sender))
    }

    fn path(&self, rest: &str) -> String {
        let Self {
            account_id, room, ..
        } = self;
        format!("/v1/accounts/{account_id}/rooms/{room}/polls{rest}")
    }

    async fn post(&self, rest: &str, body: Value) -> (StatusCode, Value) {
        post(&self.app, &self.path(rest), Some(body)).await
    }

    async fn store_event(&self, sender: &str, ts: i64, kind: &str, start: &str) -> String {
        insert_relation(
            &self.store,
            self.account_id,
            &self.room,
            sender,
            ts,
            kind,
            json!({"org.matrix.msc3381.poll.response": {"answers": ["b"]}}),
            json!({"rel_type": "m.reference", "event_id": start}),
        )
        .await
    }

    async fn make_me_moderator(&self) {
        self.store
            .upsert_room_state(&RoomStateUpsert {
                account_id: self.account_id,
                room_id: &self.room,
                event_type: "m.room.power_levels",
                state_key: "",
                event_id: "$power",
                sender: "@alice:localhost",
                origin_ts: 1,
                content: Some(json!({"users": {&self.me: 50}})),
            })
            .await
            .unwrap();
    }

    /// The type and content of each event sent so far.
    fn sent(&self) -> Vec<(&'static str, Value)> {
        self.sender
            .calls()
            .into_iter()
            .map(|call| match call {
                Call::Poll {
                    account_id,
                    room_id,
                    event_type,
                    content,
                } => {
                    assert_eq!((account_id, &room_id), (self.account_id, &self.room));
                    (event_type, content)
                }
                other => panic!("not a poll event: {other:?}"),
            })
            .collect()
    }
}

async fn post(app: &axum::Router, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    request(app, "POST", uri, body, Some(&bearer())).await
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn creating_a_poll_sends_it_once_per_transaction() {
    let room = Sending::new().await;
    let body = json!({
        "txn_id": Uuid::new_v4(),
        "question": "Lunch?",
        "answers": ["Soup", "Salad"],
        "kind": "undisclosed",
        "max_selections": 2,
        "thread_root": "$root",
    });
    // The answer IDs differ on each attempt, and the retry still matches.
    for _ in 0..2 {
        let (status, reply) = room.post("", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["event_id"], "$sent");
    }
    let sent = room.sent();
    let [(START, content)] = sent.as_slice() else {
        panic!("one poll start: {sent:?}");
    };
    let poll = axon_core::poll::Definition::parse(content).expect("a poll");
    assert_eq!(poll.question, "Lunch?");
    assert!(!poll.disclosed);
    assert_eq!(poll.max_selections, 2);
    assert_eq!(
        poll.answers.iter().map(|a| &a.text).collect::<Vec<_>>(),
        ["Soup", "Salad"]
    );
    assert_ne!(poll.answers[0].id, poll.answers[1].id);
    assert_eq!(
        content["m.relates_to"],
        json!({"rel_type": "m.thread", "event_id": "$root"})
    );

    let mut other = body.clone();
    other["answers"][1] = json!("Pie");
    let (status, reply) = room.post("", other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "conflict");

    for (field, bad) in [
        ("question", json!(" ")),
        ("answers", json!(["Soup"])),
        ("answers", json!(vec!["Soup"; 21])),
        ("answers", json!(["Soup", ""])),
        ("kind", json!("secret")),
        ("max_selections", json!(0)),
        ("max_selections", json!(3)),
        ("reply_to", json!("not an event")),
    ] {
        let mut body = body.clone();
        body[field] = bad;
        let (status, reply) = room.post("", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {reply}");
    }
    assert_eq!(room.sent().len(), 1);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_vote_is_checked_against_the_poll() {
    let room = Sending::new().await;
    let start = insert_poll(&room.store, room.account_id, &room.room, "x").await;
    let votes = format!("/{start}/votes");

    for (picked, sent) in [
        (json!(["b"]), json!(["b"])),
        (json!(["a", "a"]), json!(["a"])),
        (json!([]), json!([])),
    ] {
        let (status, reply) = room.post(&votes, json!({"answer_ids": picked})).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(
            room.sent().pop().unwrap(),
            (
                "org.matrix.msc3381.poll.response",
                json!({
                    "org.matrix.msc3381.poll.response": {"answers": sent},
                    "m.relates_to": {"rel_type": "m.reference", "event_id": start},
                })
            )
        );
    }
    for bad in [json!(["c"]), json!(["a", "b"])] {
        let (status, reply) = room.post(&votes, json!({"answer_ids": bad})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{reply}");
    }

    // A poll is only found in its own room, and not once it is redacted.
    let vote = Some(json!({"answer_ids": ["a"]}));
    let elsewhere = format!(
        "/v1/accounts/{}/rooms/!other:localhost/polls/{start}/votes",
        room.account_id
    );
    let (status, _) = post(&room.app, &elsewhere, vote).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    insert_redaction(&room.store, room.account_id, &room.room, 5_000, &start).await;
    for route in ["votes", "end"] {
        let (status, _) = room
            .post(&format!("/{start}/{route}"), json!({"answer_ids": ["a"]}))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{route}");
    }
    assert_eq!(room.sent().len(), 3);
}

/// The receipt is checked before the poll, so the retry of a vote that got
/// through returns its event after the close. A vote refused for the close gives
/// its receipt up, so the same transaction works once the poll is open again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_closed_poll_refuses_new_votes_and_replays_old_ones() {
    let room = Sending::new().await;
    let start = insert_poll(&room.store, room.account_id, &room.room, "x").await;
    let votes = format!("/{start}/votes");
    let vote = || json!({"answer_ids": ["a"], "txn_id": Uuid::new_v4()});
    let (sent, unsure, late) = (vote(), vote(), vote());
    assert_eq!(room.post(&votes, sent.clone()).await.0, StatusCode::OK);
    let lost = room.failing(Outcome::Upstream("response lost".into()));
    let path = room.path(&votes);
    let (_, reply) = post(&lost, &path, Some(unsure.clone())).await;
    assert_eq!(reply["error"]["code"], "send_outcome_unconfirmed");

    let end = room
        .store_event(
            "@alice:localhost",
            4_000,
            "org.matrix.msc3381.poll.end",
            &start,
        )
        .await;
    let (status, reply) = room.post(&votes, sent).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["event_id"], "$sent");
    let (_, reply) = room.post(&votes, unsure).await;
    assert_eq!(reply["error"]["code"], "send_outcome_unconfirmed");
    for _ in 0..2 {
        let (status, reply) = room.post(&votes, late.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(reply["error"]["code"], "poll_closed");
    }
    assert_eq!(room.sent().len(), 1);

    insert_redaction(&room.store, room.account_id, &room.room, 5_000, &end).await;
    let (status, reply) = room.post(&votes, late).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(room.sent().len(), 2);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ending_a_poll_needs_permission_and_an_open_poll() {
    let room = Sending::new().await;
    let start = insert_poll(&room.store, room.account_id, &room.room, "x").await;
    let end = format!("/{start}/end");
    let body = json!({"txn_id": Uuid::new_v4()});
    let (status, reply) = room.post(&end, body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{reply}");
    assert!(room.sent().is_empty());

    // A moderator may, and the refused transaction can be used again.
    room.make_me_moderator().await;
    let expected = (
        "org.matrix.msc3381.poll.end",
        json!({
            // An undisclosed poll's result, which closing it reveals.
            "org.matrix.msc1767.text": "The poll has ended. Top answer: Soup",
            "org.matrix.msc3381.poll.end": {},
            "m.relates_to": {"rel_type": "m.reference", "event_id": start},
        }),
    );
    let (status, reply) = room.post(&end, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(room.sent(), std::slice::from_ref(&expected));
    // The body is optional.
    let (status, reply) = post(&room.app, &room.path(&end), None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(room.sent(), [expected.clone(), expected]);

    room.store_event(&room.me, 4_000, "org.matrix.msc3381.poll.end", &start)
        .await;
    let (status, reply) = post(&room.app, &room.path(&end), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"]["code"], "poll_closed");
    let (status, _) = room.post(&end, body).await;
    assert_eq!(status, StatusCode::OK, "a replay is answered first");
    assert_eq!(room.sent().len(), 2);
}

/// The counts are partial then, so the text must not name a winner from them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_end_names_no_winner_when_a_vote_is_undecryptable() {
    let room = Sending::new().await;
    room.make_me_moderator().await;
    let start = insert_poll(&room.store, room.account_id, &room.room, "x").await;
    room.store
        .upsert_event(&NewEvent {
            event_id: &format!("$utd-{}:localhost", Uuid::new_v4()),
            room_id: &room.room,
            account_id: room.account_id,
            sender: "@carol:localhost",
            origin_ts: 3_000,
            event_type: "m.room.encrypted",
            content: None,
            raw_event: json!({
                "type": "m.room.encrypted",
                "content": {
                    "algorithm": "m.megolm.v1.aes-sha2",
                    "m.relates_to": {"rel_type": "m.reference", "event_id": start},
                },
            }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .unwrap();
    let (status, reply) = room.post(&format!("/{start}/end"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let sent = room.sent();
    let [(_, content)] = sent.as_slice() else {
        panic!("one poll end: {sent:?}");
    };
    assert_eq!(content["org.matrix.msc1767.text"], "The poll has ended.");
}
