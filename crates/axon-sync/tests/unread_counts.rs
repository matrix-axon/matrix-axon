//! Reactions, poll votes and redactions must not count as unread (#1639), and
//! the user's own profile changes must not count as reading a room (#1313).
//!
//! The "All messages" setting is a room push rule, which matches every event
//! type in the room. Removing a reaction sends an `m.room.redaction`, which no
//! default rule silences, so without `matrix-sdk-unread-reactions.patch` it
//! raises the room's badge although there is nothing new to read.
//!
//! A new display name or avatar sends an `m.room.member` to every joined room,
//! and matrix-sdk takes any event from the user as a read position, so without
//! `matrix-sdk-profile-change-receipt.patch` it marks them all read.
//!
//! Each case is a room set to "All messages". Its timeline is a message from
//! this account, which reads the room up to there, then the case's events,
//! then one message from Bob. That message always counts, so once a room has
//! any unread notification its whole timeline has been counted.

mod common;

use std::{collections::BTreeMap, time::Duration};

use matrix_sdk::ruma::{
    push::{Action, NewPushRule, NewSimplePushRule, Ruleset},
    user_id, OwnedRoomId, RoomId,
};
use matrix_sdk_ui::sync_service::SyncService;
use serde_json::{json, Value};

const ME: &str = "@me:localhost";
const BOB: &str = "@bob:localhost";

struct Case {
    name: &'static str,
    events: Vec<Value>,
    /// Notifications, mentions and unread messages from `events` alone.
    counts: (u64, u64, u64),
}

fn event(id: &str, event_type: &str, content: Value) -> Value {
    json!({
        "type": event_type,
        "event_id": id,
        "sender": BOB,
        "origin_server_ts": 2,
        "content": content,
    })
}

fn state(event_type: &str, state_key: &str, sender: &str, content: Value) -> Value {
    json!({
        "type": event_type,
        "state_key": state_key,
        "event_id": format!("${event_type}-{state_key}"),
        "sender": sender,
        "origin_server_ts": 1,
        "content": content,
    })
}

fn cases() -> Vec<Case> {
    let annotates = json!({ "rel_type": "m.annotation", "event_id": "$mine", "key": "👍" });
    let encrypted = |relates_to: Option<&Value>| {
        let mut content = json!({
            "algorithm": "m.megolm.v1.aes-sha2",
            "ciphertext": "AwgAEnB",
            "session_id": "unknown",
        });
        if let Some(relates_to) = relates_to {
            content["m.relates_to"] = relates_to.clone();
        }
        content
    };
    // A vote that doesn't parse gets no push actions, so it needs its answers.
    let vote = |event_type: &str, answers_key: &str, answers: Value| {
        let relates_to = json!({ "rel_type": "m.reference", "event_id": "$mine" });
        let content = json!({ "m.relates_to": relates_to, answers_key: answers });
        event("$case", event_type, content)
    };
    let redaction = |target: &str| {
        let mut event = event("$case", "m.room.redaction", json!({ "redacts": target }));
        event["redacts"] = json!(target);
        event
    };
    // An unread message, then this account's own membership event.
    let unread_then_own_member = |previous: Option<&str>| {
        let mut own = state("m.room.member", ME, ME, json!({ "membership": "join" }));
        own["event_id"] = json!("$own-member");
        if let Some(previous) = previous {
            own["unsigned"] = json!({ "prev_content": { "membership": previous } });
        }
        let text = json!({ "msgtype": "m.text", "body": "hi" });
        vec![event("$case", "m.room.message", text), own]
    };
    vec![
        Case {
            name: "message",
            events: vec![event(
                "$case",
                "m.room.message",
                json!({ "msgtype": "m.text", "body": "hi" }),
            )],
            counts: (1, 0, 1),
        },
        Case {
            name: "undecryptable-message",
            events: vec![event("$case", "m.room.encrypted", encrypted(None))],
            counts: (1, 0, 1),
        },
        // Only an annotation marks an encrypted event as a reaction.
        Case {
            name: "undecryptable-thread-reply",
            events: vec![event(
                "$case",
                "m.room.encrypted",
                encrypted(Some(
                    &json!({ "rel_type": "m.thread", "event_id": "$mine" }),
                )),
            )],
            counts: (1, 0, 1),
        },
        Case {
            name: "reaction",
            events: vec![event(
                "$case",
                "m.reaction",
                json!({ "m.relates_to": annotates }),
            )],
            counts: (0, 0, 0),
        },
        Case {
            name: "reaction-with-a-mention",
            events: vec![event(
                "$case",
                "m.reaction",
                json!({ "m.relates_to": annotates, "m.mentions": { "user_ids": [ME] } }),
            )],
            counts: (0, 0, 0),
        },
        Case {
            name: "undecryptable-reaction",
            events: vec![event(
                "$case",
                "m.room.encrypted",
                encrypted(Some(&annotates)),
            )],
            counts: (0, 0, 0),
        },
        Case {
            name: "removed-reaction",
            events: vec![
                event(
                    "$reaction",
                    "m.reaction",
                    json!({ "m.relates_to": annotates }),
                ),
                redaction("$reaction"),
            ],
            counts: (0, 0, 0),
        },
        Case {
            name: "poll-vote",
            events: vec![vote("m.poll.response", "m.selections", json!(["yes"]))],
            counts: (0, 0, 0),
        },
        Case {
            name: "unstable-poll-vote",
            events: vec![vote(
                "org.matrix.msc3381.poll.response",
                "org.matrix.msc3381.poll.response",
                json!({ "answers": ["yes"] }),
            )],
            counts: (0, 0, 0),
        },
        // Deleting a message leaves nothing to read, and the target need not
        // be loaded.
        Case {
            name: "redaction-of-an-unloaded-event",
            events: vec![redaction("$long-gone")],
            counts: (0, 0, 0),
        },
        Case {
            name: "own-profile-change",
            events: unread_then_own_member(Some("join")),
            counts: (1, 0, 1),
        },
        // Joining a room does read what came before.
        Case {
            name: "own-rejoin",
            events: unread_then_own_member(Some("leave")),
            counts: (0, 0, 0),
        },
        Case {
            name: "own-join",
            events: unread_then_own_member(None),
            counts: (0, 0, 0),
        },
    ]
}

fn room_id(case: &Case) -> OwnedRoomId {
    RoomId::parse(format!("!{}:localhost", case.name)).unwrap()
}

fn room(case: &Case) -> Value {
    let text = |body: &str| json!({ "msgtype": "m.text", "body": body });
    let mut mine = event("$mine", "m.room.message", text("mine"));
    mine["sender"] = json!(ME);
    let mut timeline = vec![mine];
    timeline.extend(case.events.iter().cloned());
    timeline.push(event("$last", "m.room.message", text("last")));
    json!({
        "initial": true,
        "bump_stamp": 1,
        "required_state": [
            state("m.room.create", "", ME, json!({ "room_version": "11" })),
            state("m.room.member", ME, ME, json!({ "membership": "join" })),
            state("m.room.member", BOB, BOB, json!({ "membership": "join" })),
            state("m.room.power_levels", "", ME, json!({ "users": { ME: 100 } })),
        ],
        "timeline": timeline,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_new_messages_are_unread_in_an_all_messages_room() {
    let cases = cases();
    let mut rules = Ruleset::server_default(user_id!("@me:localhost"));
    // Not every homeserver supplies the MSC3930 rule, which silences votes
    // that use the unstable event type.
    rules
        .override_
        .retain(|rule| !rule.rule_id.contains("poll_response"));
    for case in &cases {
        // What `set_room_notification_mode(AllMessages)` writes.
        let rule = NewSimplePushRule::new(room_id(case), vec![Action::Notify]);
        rules.insert(NewPushRule::Room(rule), None, None).unwrap();
    }
    let rooms: BTreeMap<_, _> = cases.iter().map(|c| (room_id(c), room(c))).collect();

    let first = json!({
        "pos": "1",
        "lists": { "all_rooms": { "count": cases.len() } },
        "rooms": rooms,
        "extensions": { "account_data": { "global": [
            { "type": "m.push_rules", "content": { "global": rules } },
        ] } },
    });
    let router = common::homeserver(move |since, body| {
        let mut response = if body["conn_id"] == "encryption" || since.is_some() {
            json!({ "pos": "2" })
        } else {
            first.clone()
        };
        response["txn_id"] = body["txn_id"].clone();
        response
    });
    let client = common::client_for(common::serve(router).await).await;

    // As `run_account` builds it.
    let sync_service = SyncService::builder(client.clone())
        .with_room_list_timeline_limit(20)
        .with_offline_mode()
        .build()
        .await
        .unwrap();
    sync_service.start().await;

    let mut wrong = Vec::new();
    for case in &cases {
        let room_id = room_id(case);
        let counts = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(room) = client.get_room(&room_id) {
                    if room.num_unread_notifications() > 0 {
                        return (
                            room.num_unread_notifications(),
                            room.num_unread_mentions(),
                            room.num_unread_messages(),
                        );
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{}: Bob's message was never counted", case.name));
        let (notifications, mentions, messages) = case.counts;
        let expected = (notifications + 1, mentions, messages + 1);
        if counts != expected {
            wrong.push(format!("{}: {counts:?}, not {expected:?}", case.name));
        }
    }
    sync_service.stop().await;
    assert!(
        wrong.is_empty(),
        "(notifications, mentions, messages): {wrong:#?}"
    );
}
