//! Polls (ADR 0155) as clients read them: `poll` on timeline and linked events,
//! and `GET …/events/{event_id}/poll`. The counting rules are pinned in
//! `axon-store`'s `polls` tests.
use super::*;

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
