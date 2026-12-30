//! Telling clients that a poll's result may have changed (ADR 0155 section 6).
//!
//! The frame names the poll and carries no counts: a client showing it reads it
//! again. It is best effort, like every live frame. A client that missed one
//! gets the right result from its next read.

use axon_core::{poll, LiveFrame, PollChangedFrame};
use axon_store::{PollRef, Store};
use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Whether storing this event may change a poll's result, so that ordinary
/// messages cost no lookup. `raw` is the event as dispatched. A redaction and an
/// undecryptable event that refers to another one need the store to tell
/// whether a poll is involved.
pub(crate) fn may_affect_poll(event_type: &str, raw: &Value) -> bool {
    match event_type {
        "m.room.redaction" => true,
        "m.room.encrypted" => raw
            .pointer("/content/m.relates_to/rel_type")
            .is_some_and(|rel_type| rel_type == "m.reference"),
        other => poll::is_start(other) || poll::is_response(other) || poll::is_end(other),
    }
}

/// Announce the polls that the stored events `event_ids` affect, once each.
pub(crate) async fn publish_affected(
    store: &Store,
    live_tx: &broadcast::Sender<LiveFrame>,
    account_id: Uuid,
    event_ids: &[String],
) {
    if event_ids.is_empty() || live_tx.receiver_count() == 0 {
        return;
    }
    match store.polls_affected_by(account_id, event_ids).await {
        Ok(polls) => publish(live_tx, account_id, polls),
        Err(err) => {
            tracing::warn!(%account_id, events = event_ids.len(), first_event_id = event_ids[0], reason = err.diagnostic_reason(), "could not look up the polls these events affect; clients may show old results");
        }
    }
}

/// Announce the polls in a room whose end a power-level change may have made
/// valid, or stopped being valid.
pub(crate) async fn publish_ended_by_others(
    store: &Store,
    live_tx: &broadcast::Sender<LiveFrame>,
    account_id: Uuid,
    room_id: &str,
) {
    if live_tx.receiver_count() == 0 {
        return;
    }
    match store.polls_ended_by_others(account_id, room_id).await {
        Ok(polls) => publish(live_tx, account_id, polls),
        Err(err) => {
            tracing::warn!(%account_id, room_id, reason = err.diagnostic_reason(), "could not look up the room's closed polls; clients may show an old state");
        }
    }
}

pub(crate) fn publish(
    live_tx: &broadcast::Sender<LiveFrame>,
    account_id: Uuid,
    polls: Vec<PollRef>,
) {
    for PollRef { room_id, event_id } in polls {
        tracing::debug!(%account_id, room_id, event_id, "poll changed");
        let _ = live_tx.send(LiveFrame::PollChanged(PollChangedFrame {
            account_id,
            room_id,
            event_id,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use axon_store::NewEvent;
    use matrix_sdk::ruma::events::poll::unstable_start::UnstablePollStartContentBlock;
    use matrix_sdk::ruma::events::poll::{compile_unstable_poll_results, PollResponseData};
    use matrix_sdk::ruma::{MilliSecondsSinceUnixEpoch, OwnedUserId, UInt};
    use serde_json::json;

    #[test]
    fn only_events_that_can_involve_a_poll_are_looked_up() {
        let related = |rel_type: &str| json!({ "content": { "m.relates_to": { "rel_type": rel_type, "event_id": "$e" } } });
        for event_type in poll::START_TYPES
            .iter()
            .chain(&poll::RESPONSE_TYPES)
            .chain(&poll::END_TYPES)
            .chain(&["m.room.redaction"])
        {
            assert!(may_affect_poll(event_type, &json!({})), "{event_type}");
        }
        assert!(may_affect_poll("m.room.encrypted", &related("m.reference")));
        assert!(!may_affect_poll("m.room.encrypted", &related("m.thread")));
        assert!(!may_affect_poll("m.room.message", &related("m.reference")));
    }

    /// ruma's own types, which Element X uses, read what Axon sends.
    #[test]
    fn ruma_reads_the_events_axon_sends() {
        use axon_core::Relation;
        use matrix_sdk::ruma::events::poll::start::PollKind;
        use matrix_sdk::ruma::events::poll::unstable_end::UnstablePollEndEventContent;
        use matrix_sdk::ruma::events::poll::unstable_response::UnstablePollResponseEventContent;
        use matrix_sdk::ruma::events::poll::unstable_start::UnstablePollStartEventContent;

        let poll = poll::Definition {
            question: "Lunch?".to_owned(),
            answers: vec![poll::Answer {
                id: "a".to_owned(),
                text: "Soup".to_owned(),
            }],
            disclosed: true,
            max_selections: 1,
        };
        let start = poll::Outgoing::Start {
            poll: &poll,
            relation: Relation {
                reply_to: None,
                thread_root: Some("$root"),
            },
        };
        let UnstablePollStartEventContent::New(read) =
            serde_json::from_value(start.content()).expect("start")
        else {
            panic!("a new poll");
        };
        assert_eq!(read.text.as_deref(), Some("Lunch?\n1. Soup"));
        assert_eq!(read.poll_start.question.text, "Lunch?");
        assert_eq!(read.poll_start.answers[0].text, "Soup");
        assert_eq!(read.poll_start.kind, PollKind::Disclosed);
        assert!(read.relates_to.is_some());

        let answers = ["a".to_owned()];
        let vote = poll::Outgoing::Vote {
            poll: "$poll",
            answers: &answers,
        };
        let read: UnstablePollResponseEventContent =
            serde_json::from_value(vote.content()).expect("vote");
        assert_eq!(read.poll_response.answers, answers);
        assert_eq!(read.relates_to.event_id, "$poll");

        let end = poll::Outgoing::End {
            poll: "$poll",
            text: "over",
        };
        let read: UnstablePollEndEventContent = serde_json::from_value(end.content()).expect("end");
        assert_eq!(read.text, "over");
        assert_eq!(read.relates_to.event_id, "$poll");
    }

    /// Random votes on random polls count the same here as in ruma. The senders'
    /// timestamps are distinct, because on a tie ruma keeps the first response it
    /// is given and ADR 0155 the last one stored.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn votes_count_as_ruma_counts_them() {
        let store = Store::connect(&std::env::var("DATABASE_URL").expect("DATABASE_URL"), 2)
            .await
            .expect("connect");
        let account = store
            .upsert_account(
                &format!("@poll-ruma-{}:localhost", Uuid::new_v4()),
                "https://hs",
            )
            .await
            .expect("account")
            .account_id;
        // A fixed linear congruential generator, so a failure repeats.
        let mut state: u64 = 155;
        let mut random = move |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % below
        };
        let mut counted = 0;
        for case in 0..40 {
            let answers = 1 + random(5);
            let start = json!({
                "org.matrix.msc3381.poll.start": {
                    "kind": "org.matrix.msc3381.poll.disclosed",
                    "max_selections": 1 + random(3),
                    "question": { "org.matrix.msc1767.text": "Q" },
                    "answers": (0..answers)
                        .map(|n| json!({ "id": n.to_string(), "org.matrix.msc1767.text": "A" }))
                        .collect::<Vec<_>>(),
                },
            });
            let (room, poll_id) = (format!("!{case}:localhost"), format!("$poll-{case}"));
            let store_event =
                |id: String, sender: String, ts: i64, kind: &'static str, content: Value| {
                    let (store, room) = (&store, &room);
                    async move {
                        store
                            .upsert_event(&NewEvent {
                                event_id: &id,
                                room_id: room,
                                account_id: account,
                                sender: &sender,
                                origin_ts: ts,
                                event_type: kind,
                                content: Some(content.clone()),
                                raw_event: json!({ "type": kind, "content": content }),
                                megolm_session_id: None,
                                redacts: None,
                                relates_to: content.get("m.relates_to").cloned(),
                                decrypted_body_text: None,
                            })
                            .await
                            .expect("store event");
                    }
                };
            store_event(
                poll_id.clone(),
                "@c:localhost".to_owned(),
                1,
                poll::START_TYPES[0],
                start.clone(),
            )
            .await;
            let mut times: Vec<i64> = (2..22).collect();
            let mut votes: Vec<(OwnedUserId, i64, Vec<String>)> = Vec::new();
            for vote in 0..random(20) {
                let ts = times.swap_remove(random(times.len() as u64) as usize);
                // One ID past the last answer, so some votes are spoiled.
                let picked: Vec<String> = (0..random(5))
                    .map(|_| random(answers + 1).to_string())
                    .collect();
                let sender = format!("@u{}:localhost", random(6));
                store_event(
                    format!("$vote-{case}-{vote}"),
                    sender.clone(),
                    ts,
                    poll::RESPONSE_TYPES[0],
                    json!({
                        "org.matrix.msc3381.poll.response": { "answers": picked },
                        "m.relates_to": { "rel_type": "m.reference", "event_id": poll_id },
                    }),
                )
                .await;
                votes.push((sender.try_into().unwrap(), ts, picked));
            }
            let closed_at = (random(2) == 0).then(|| 2 + random(20) as i64);
            if let Some(ts) = closed_at {
                store_event(
                    format!("$end-{case}"),
                    "@c:localhost".to_owned(),
                    ts,
                    poll::END_TYPES[0],
                    json!({ "m.relates_to": { "rel_type": "m.reference", "event_id": poll_id } }),
                )
                .await;
            }

            let block: UnstablePollStartContentBlock =
                serde_json::from_value(start["org.matrix.msc3381.poll.start"].clone()).unwrap();
            let millis = |ts: i64| MilliSecondsSinceUnixEpoch(UInt::try_from(ts).unwrap());
            let ruma = compile_unstable_poll_results(
                &block,
                votes.iter().map(|(sender, ts, picked)| PollResponseData {
                    sender,
                    origin_server_ts: millis(*ts),
                    selections: picked,
                }),
                closed_at.map(millis),
            );
            let ours = store.poll(account, &poll_id).await.unwrap().expect("poll");
            assert_eq!(ours.closed_at, closed_at);
            for answer in &ours.answers {
                let expected: BTreeSet<&str> = ruma[answer.id.as_str()]
                    .iter()
                    .map(|user| user.as_str())
                    .collect();
                let voters = answer.voters.as_ref().expect("disclosed");
                assert_eq!(answer.count, Some(expected.len() as u64), "case {case}");
                assert_eq!(
                    voters.iter().map(String::as_str).collect::<BTreeSet<_>>(),
                    expected,
                    "case {case}, answer {}",
                    answer.id
                );
                counted += expected.len();
            }
        }
        assert!(counted > 40, "the cases have votes to compare: {counted}");
        sqlx_core::query::query("DELETE FROM accounts WHERE account_id = $1")
            .bind(account)
            .execute(store.pool())
            .await
            .unwrap();
    }
}
