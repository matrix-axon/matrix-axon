//! Matrix polls (MSC3381, ADR 0155): the event types, a reader for both wire
//! forms, the content Axon sends, and the vote tally.
//!
//! The unstable `org.matrix.msc3381.poll.*` form is what clients send today; the
//! stable `m.poll.*` form is only allowed in room versions that do not exist
//! yet. Both are read into the same shape, so nothing past this module handles
//! a wire format. ruma's content types are not used: they refuse a poll with
//! more than twenty answers, where the MSC says to truncate it.
//!
//! What this module cannot see, `axon-store` applies in SQL before the tally:
//! which end closes the poll, which responses are late or redacted, and which
//! response of each sender is the latest.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::link_preview::relation_content;
use crate::Relation;

/// Poll start types, unstable first.
pub const START_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.start", "m.poll.start"];
/// Poll response (vote) types, unstable first.
pub const RESPONSE_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.response", "m.poll.response"];
/// Poll end types, unstable first.
pub const END_TYPES: [&str; 2] = ["org.matrix.msc3381.poll.end", "m.poll.end"];

/// The `kind`s that show results while the poll is open: unstable, stable, and
/// the stable name matrix-js-sdk defines, which differs from the MSC's. Any
/// other kind, or none, hides them until the poll closes.
pub const DISCLOSED_KINDS: [&str; 3] = [
    "org.matrix.msc3381.poll.disclosed",
    "m.disclosed",
    "m.poll.disclosed",
];

/// The start event's key holding the poll itself, unstable first. The store's
/// edit query looks them up in the same order.
pub const START_BLOCKS: [&str; 2] = ["org.matrix.msc3381.poll.start", "m.poll"];

/// The unstable `kind` of a poll that hides its results until it closes.
const UNDISCLOSED_KIND: &str = "org.matrix.msc3381.poll.undisclosed";

/// The unstable key for an event's plain text (MSC1767).
const TEXT: &str = "org.matrix.msc1767.text";

/// The longest list of top answers an end's text names, in bytes.
const MAX_CLOSING_ANSWERS_BYTES: usize = 1_024;

/// The MSC's limit. Later answers are dropped, so a vote for one is spoiled.
pub const MAX_ANSWERS: usize = 20;

/// Whether `event_type` is a poll start.
pub fn is_start(event_type: &str) -> bool {
    START_TYPES.contains(&event_type)
}

/// Whether `event_type` is a vote.
pub fn is_response(event_type: &str) -> bool {
    RESPONSE_TYPES.contains(&event_type)
}

/// Whether `event_type` closes a poll.
pub fn is_end(event_type: &str) -> bool {
    END_TYPES.contains(&event_type)
}

/// One answer of a poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The ID that votes name.
    pub id: String,
    /// Plain text.
    pub text: String,
}

/// A poll as its start event, or an edit of it, defines it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// Plain-text question.
    pub question: String,
    /// One to [`MAX_ANSWERS`] answers, with distinct IDs.
    pub answers: Vec<Answer>,
    /// Whether results show while the poll is open.
    pub disclosed: bool,
    /// How many answers one person may pick, at least 1.
    pub max_selections: u64,
}

impl Definition {
    /// Read a start event's `content`, or an edit's `m.new_content`. `None`
    /// unless it has a question and at least one usable answer.
    pub fn parse(content: &Value) -> Option<Self> {
        let block = start_block(content)?;
        let question = text(block.get("question")?).filter(|text| !is_blank(text))?;
        let mut answers: Vec<Answer> = Vec::new();
        for answer in block.get("answers")?.as_array()? {
            if answers.len() == MAX_ANSWERS {
                break;
            }
            let id = ["id", "m.id"]
                .iter()
                .find_map(|key| answer.get(key))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            let (Some(id), Some(text)) = (id, text(answer)) else {
                continue;
            };
            if answers.iter().all(|known| known.id != id) {
                answers.push(Answer {
                    id: id.to_owned(),
                    text: text.to_owned(),
                });
            }
        }
        if answers.is_empty() {
            return None;
        }
        Some(Self {
            question: question.to_owned(),
            answers,
            disclosed: is_disclosed(content),
            max_selections: block
                .get("max_selections")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1),
        })
    }

    /// The question and numbered answers, as Element Web words the fallback.
    fn fallback_text(&self) -> String {
        let mut out = self.question.clone();
        for (index, answer) in self.answers.iter().enumerate() {
            out.push_str(&format!("\n{}. {}", index + 1, answer.text));
        }
        out
    }
}

/// Whether a start's `content`, or an edit's `m.new_content`, shows results
/// while the poll is open. An unknown or missing `kind` does not.
pub fn is_disclosed(content: &Value) -> bool {
    start_block(content)
        .and_then(|block| block.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|kind| DISCLOSED_KINDS.contains(&kind))
}

/// The text to store for a poll start: the event's own fallback text, or one
/// built from the poll. An edit takes it from `m.new_content`, and only when
/// that is a well-formed poll. The store counts an edit as valid by whether it
/// has text, so an edit that would leave the poll without answers has none.
pub fn start_text(content: &Value) -> Option<String> {
    let is_edit = content
        .pointer("/m.relates_to/rel_type")
        .is_some_and(|rel_type| rel_type == "m.replace");
    if is_edit {
        return definition_text(content.get("m.new_content")?);
    }
    definition_text(content).or_else(|| own_text(content))
}

/// The text of a well-formed poll, `None` for anything else.
pub fn definition_text(content: &Value) -> Option<String> {
    let definition = Definition::parse(content)?;
    Some(own_text(content).unwrap_or_else(|| definition.fallback_text()))
}

/// The answers a response picked, or `None` when it carries no list of answer
/// IDs. An empty list withdraws the sender's vote.
pub fn selections(content: &Value) -> Option<Vec<String>> {
    content
        .get(RESPONSE_TYPES[0])
        .and_then(|block| block.get("answers"))
        .or_else(|| content.get("m.selections"))?
        .as_array()?
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect()
}

fn start_block(content: &Value) -> Option<&Value> {
    START_BLOCKS.iter().find_map(|key| content.get(key))
}

fn own_text(content: &Value) -> Option<String> {
    text(content)
        .filter(|text| !is_blank(text))
        .map(str::to_owned)
}

/// The plain text of an extensible-events object, in either form.
fn text(value: &Value) -> Option<&str> {
    if let Some(text) = value.get(TEXT).and_then(Value::as_str) {
        return Some(text);
    }
    value.get("m.text")?.as_array()?.iter().find_map(|part| {
        let plain = part
            .get("mimetype")
            .is_none_or(|mimetype| mimetype == "text/plain");
        part.get("body").and_then(Value::as_str).filter(|_| plain)
    })
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// A poll event for Axon to send, always in the unstable form: the MSC allows the
/// stable one only in room versions that do not exist yet.
#[derive(Debug, Clone, Copy)]
pub enum Outgoing<'a> {
    /// A new poll.
    Start {
        /// The poll, with the answer IDs that votes will name.
        poll: &'a Definition,
        /// The message it replies to and the thread it is in.
        relation: Relation<'a>,
    },
    /// The account's vote, which replaces any earlier one.
    Vote {
        /// The poll's start event.
        poll: &'a str,
        /// The answers picked. Empty withdraws the vote.
        answers: &'a [String],
    },
    /// Closes a poll.
    End {
        /// The poll's start event.
        poll: &'a str,
        /// What a client that cannot show polls displays. See [`closing_text`].
        text: &'a str,
    },
}

impl Outgoing<'_> {
    /// The Matrix event type.
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::Start { .. } => START_TYPES[0],
            Self::Vote { .. } => RESPONSE_TYPES[0],
            Self::End { .. } => END_TYPES[0],
        }
    }

    /// The event's content.
    pub fn content(&self) -> Value {
        let refers_to = |start: &str| json!({ "rel_type": "m.reference", "event_id": start });
        match *self {
            Self::Start { poll, relation } => {
                let answers: Vec<Value> = poll
                    .answers
                    .iter()
                    .map(|answer| json!({ "id": answer.id, TEXT: answer.text }))
                    .collect();
                let mut content = json!({
                    TEXT: poll.fallback_text(),
                    START_BLOCKS[0]: {
                        "kind": if poll.disclosed { DISCLOSED_KINDS[0] } else { UNDISCLOSED_KIND },
                        "max_selections": poll.max_selections,
                        "question": { TEXT: poll.question },
                        "answers": answers,
                    },
                });
                if let Some(relation) = relation_content(relation) {
                    content["m.relates_to"] = relation;
                }
                content
            }
            Self::Vote { poll, answers } => json!({
                RESPONSE_TYPES[0]: { "answers": answers },
                "m.relates_to": refers_to(poll),
            }),
            Self::End { poll, text } => json!({
                TEXT: text,
                END_TYPES[0]: {},
                "m.relates_to": refers_to(poll),
            }),
        }
    }
}

/// The text of the end event Axon sends, worded as Element Web does, from each
/// answer's text and votes. Only other clients show it: Axon never reads an
/// end's text. `complete` is false when some votes could not be decrypted, and
/// the text then names no winner.
pub fn closing_text<'a>(
    results: impl IntoIterator<Item = (&'a str, u64)>,
    complete: bool,
) -> String {
    const ENDED: &str = "The poll has ended.";
    if !complete {
        return ENDED.to_owned();
    }
    let mut most = 0;
    let mut top: Vec<&str> = Vec::new();
    for (text, votes) in results {
        if votes > most {
            most = votes;
            top.clear();
        }
        if votes == most {
            top.push(text);
        }
    }
    if most == 0 {
        return format!("{ENDED} No votes were cast.");
    }
    let label = if top.len() == 1 {
        "Top answer"
    } else {
        "Top answers"
    };
    let answers = top.join(", ");
    if answers.len() > MAX_CLOSING_ANSWERS_BYTES {
        return ENDED.to_owned();
    }
    format!("{ENDED} {label}: {answers}")
}

/// Counts votes for one poll. Feed it one response per sender: the latest one
/// that is neither late nor redacted.
#[derive(Debug, Clone)]
pub struct Tally {
    index: HashMap<String, usize>,
    max_selections: usize,
    counts: Vec<u64>,
    voter_count: u64,
}

impl Tally {
    /// An empty tally for `poll`.
    pub fn new(poll: &Definition) -> Self {
        Self {
            index: poll
                .answers
                .iter()
                .enumerate()
                .map(|(index, answer)| (answer.id.clone(), index))
                .collect(),
            max_selections: usize::try_from(poll.max_selections).unwrap_or(usize::MAX),
            counts: vec![0; poll.answers.len()],
            voter_count: 0,
        }
    }

    /// Count one sender's response and return the positions of the answers it
    /// picked, in the order picked. Empty for a withdrawn vote and for a
    /// spoiled one: a malformed response, or one naming an unknown answer
    /// anywhere in it, even past `max_selections`.
    pub fn add(&mut self, response: &Value) -> Vec<usize> {
        let picked: Option<Vec<usize>> = selections(response).and_then(|ids| {
            ids.iter()
                .map(|id| self.index.get(id.as_str()).copied())
                .collect()
        });
        let mut counted = Vec::new();
        for index in picked
            .unwrap_or_default()
            .into_iter()
            .take(self.max_selections)
        {
            if !counted.contains(&index) {
                counted.push(index);
                self.counts[index] += 1;
            }
        }
        self.voter_count += u64::from(!counted.is_empty());
        counted
    }

    /// Votes per answer, in the poll's answer order.
    pub fn counts(&self) -> &[u64] {
        &self.counts
    }

    /// How many people have a vote that counts.
    pub fn voter_count(&self) -> u64 {
        self.voter_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unstable(kind: &str, max_selections: u64) -> Value {
        json!({
            "org.matrix.msc1767.text": "Lunch?\n1. Soup\n2. Salad",
            "org.matrix.msc3381.poll.start": {
                "kind": kind,
                "max_selections": max_selections,
                "question": { "org.matrix.msc1767.text": "Lunch?" },
                "answers": [
                    { "id": "a", "org.matrix.msc1767.text": "Soup" },
                    { "id": "b", "org.matrix.msc1767.text": "Salad" },
                ],
            },
        })
    }

    fn vote(ids: &[&str]) -> Value {
        json!({ "org.matrix.msc3381.poll.response": { "answers": ids } })
    }

    #[test]
    fn both_forms_read_the_same() {
        let stable = json!({
            "m.text": [
                { "mimetype": "text/html", "body": "<b>Lunch?</b>" },
                { "body": "Lunch?\n1. Soup\n2. Salad" },
            ],
            "m.poll": {
                "kind": "m.disclosed",
                "max_selections": 2,
                "question": { "m.text": [{ "body": "Lunch?" }] },
                "answers": [
                    { "m.id": "a", "m.text": [{ "body": "Soup", "mimetype": "text/plain" }] },
                    { "m.id": "b", "m.text": [{ "body": "Salad" }] },
                ],
            },
        });
        let unstable = unstable("org.matrix.msc3381.poll.disclosed", 2);
        let poll = Definition::parse(&unstable).expect("unstable");
        assert_eq!(Definition::parse(&stable).expect("stable"), poll);
        assert_eq!(start_text(&stable), start_text(&unstable));
        assert!(poll.disclosed);
        assert_eq!(poll.max_selections, 2);
        assert_eq!(selections(&vote(&["a"])), Some(vec!["a".to_owned()]));
        assert_eq!(
            selections(&json!({ "m.selections": ["a"] })),
            Some(vec!["a".to_owned()])
        );
    }

    #[test]
    fn only_a_known_disclosed_kind_discloses() {
        for kind in DISCLOSED_KINDS {
            assert!(is_disclosed(&unstable(kind, 1)), "{kind}");
        }
        for kind in ["org.matrix.msc3381.poll.undisclosed", "m.undisclosed", "x"] {
            assert!(!is_disclosed(&unstable(kind, 1)), "{kind}");
        }
        assert!(!is_disclosed(&json!({ "m.poll": {} })));
    }

    #[test]
    fn answers_past_the_twentieth_are_dropped_and_repeated_ids_keep_the_first() {
        let mut answers: Vec<Value> = (0..25)
            .map(|n| json!({ "id": format!("a{n}"), "org.matrix.msc1767.text": n.to_string() }))
            .collect();
        answers.insert(1, json!({ "id": "a0", "org.matrix.msc1767.text": "again" }));
        answers.insert(1, json!({ "id": "no text" }));
        let poll = Definition::parse(&json!({ "org.matrix.msc3381.poll.start": {
            "question": { "org.matrix.msc1767.text": "Q" }, "answers": answers,
        }}))
        .expect("poll");
        assert_eq!(poll.answers.len(), MAX_ANSWERS);
        assert_eq!(poll.answers[0].text, "0");
        assert_eq!(poll.answers[19].id, "a19");
        assert_eq!(poll.max_selections, 1);
        let mut tally = Tally::new(&poll);
        assert!(tally.add(&vote(&["a20"])).is_empty(), "spoiled");
    }

    #[test]
    fn a_poll_needs_a_question_and_an_answer() {
        let mut no_answers = unstable("m.disclosed", 1);
        no_answers["org.matrix.msc3381.poll.start"]["answers"] = json!([]);
        assert_eq!(Definition::parse(&no_answers), None);
        let mut blank = unstable("m.disclosed", 1);
        blank["org.matrix.msc3381.poll.start"]["question"] =
            json!({ "org.matrix.msc1767.text": "  " });
        assert_eq!(Definition::parse(&blank), None);
        assert_eq!(Definition::parse(&json!({})), None);
    }

    #[test]
    fn text_is_the_events_own_or_built_from_the_poll() {
        let mut content = unstable("m.disclosed", 1);
        content["org.matrix.msc1767.text"] = json!("own words");
        assert_eq!(start_text(&content).as_deref(), Some("own words"));
        content
            .as_object_mut()
            .unwrap()
            .remove("org.matrix.msc1767.text");
        assert_eq!(
            start_text(&content).as_deref(),
            Some("Lunch?\n1. Soup\n2. Salad")
        );
        // An original that is not a usable poll still has its text to show.
        assert_eq!(
            start_text(&json!({ "org.matrix.msc1767.text": "broken" })).as_deref(),
            Some("broken")
        );
    }

    #[test]
    fn an_edit_has_text_only_when_it_is_a_whole_poll() {
        let edit = |new_content: Value| {
            json!({
                "org.matrix.msc1767.text": "* edited",
                "m.new_content": new_content,
                "m.relates_to": { "rel_type": "m.replace", "event_id": "$poll" },
            })
        };
        assert_eq!(
            start_text(&edit(unstable("m.disclosed", 1))).as_deref(),
            Some("Lunch?\n1. Soup\n2. Salad")
        );
        assert_eq!(
            start_text(&edit(json!({ "org.matrix.msc1767.text": "just text" }))),
            None
        );
    }

    #[test]
    fn selections_are_cut_then_deduplicated() {
        let poll = Definition::parse(&unstable("m.disclosed", 2)).unwrap();
        let mut tally = Tally::new(&poll);
        assert_eq!(tally.add(&vote(&["b", "a"])), [1, 0]);
        assert_eq!(tally.add(&vote(&["a", "a", "b"])), [0]);
        assert!(tally.add(&vote(&["a", "b", "unknown"])).is_empty());
        assert!(tally.add(&vote(&[])).is_empty());
        assert!(tally.add(&json!({})).is_empty());
        assert!(tally.add(&json!({ "m.selections": ["a", 1] })).is_empty());
        assert_eq!(tally.counts(), [2, 1]);
        assert_eq!(tally.voter_count(), 2);
    }

    #[test]
    fn a_sent_poll_reads_back_the_same() {
        for disclosed in [true, false] {
            let poll = Definition {
                question: "Lunch?".to_owned(),
                answers: ["Soup", "Salad"]
                    .into_iter()
                    .enumerate()
                    .map(|(n, text)| Answer {
                        id: n.to_string(),
                        text: text.to_owned(),
                    })
                    .collect(),
                disclosed,
                max_selections: 2,
            };
            let start = |relation| {
                Outgoing::Start {
                    poll: &poll,
                    relation,
                }
                .content()
            };
            let content = start(Relation::default());
            assert_eq!(Definition::parse(&content), Some(poll.clone()));
            assert_eq!(
                start_text(&content).as_deref(),
                Some("Lunch?\n1. Soup\n2. Salad")
            );
            assert!(content.get("m.relates_to").is_none());
            assert_eq!(
                start(Relation {
                    reply_to: Some("$reply"),
                    thread_root: Some("$root"),
                })["m.relates_to"],
                json!({
                    "rel_type": "m.thread",
                    "event_id": "$root",
                    "m.in_reply_to": { "event_id": "$reply" },
                })
            );
        }
    }

    #[test]
    fn a_sent_vote_and_end_refer_to_the_poll() {
        let picked = ["a".to_owned(), "b".to_owned()];
        for answers in [&picked[..], &[]] {
            let vote = Outgoing::Vote {
                poll: "$poll",
                answers,
            };
            assert!(is_response(vote.event_type()));
            assert_eq!(selections(&vote.content()).as_deref(), Some(answers));
        }
        let end = Outgoing::End {
            poll: "$poll",
            text: "over",
        };
        assert_eq!(
            (end.event_type(), end.content()),
            (
                "org.matrix.msc3381.poll.end",
                json!({
                    "org.matrix.msc1767.text": "over",
                    "org.matrix.msc3381.poll.end": {},
                    "m.relates_to": { "rel_type": "m.reference", "event_id": "$poll" },
                })
            )
        );
    }

    #[test]
    fn closing_text_names_the_top_answers() {
        for (votes, expected) in [
            ([0, 0, 0], "The poll has ended. No votes were cast."),
            ([1, 2, 0], "The poll has ended. Top answer: Salad"),
            ([2, 1, 2], "The poll has ended. Top answers: Soup, Pie"),
        ] {
            let results = ["Soup", "Salad", "Pie"].into_iter().zip(votes);
            assert_eq!(closing_text(results, true), expected);
        }
        assert_eq!(closing_text([("Soup", 1)], false), "The poll has ended.");
        let long = "x".repeat(MAX_CLOSING_ANSWERS_BYTES + 1);
        assert_eq!(
            closing_text([(long.as_str(), 1)], true),
            "The poll has ended."
        );
    }
}
