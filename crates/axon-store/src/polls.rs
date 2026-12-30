//! Reading Matrix polls (ADR 0155). A poll is a start event, votes, and at most
//! one end that counts. The homeserver does not count votes, so the rules for
//! that live here, for every client: SQL picks the definition, the end and each
//! person's latest vote, and [`axon_core::poll::Tally`] checks and counts them.

use std::collections::HashMap;
use std::sync::LazyLock;

use axon_core::poll::{self, Definition, Tally};
use futures_util::TryStreamExt;
use serde_json::Value;
use sqlx_core::row::Row;
use sqlx_postgres::{PgRow, Postgres};
use uuid::Uuid;

use crate::event_visibility::{event_is_redacted, may_redact_others};
use crate::events::{is_edit_of, latest_edit_lateral, sql_list, TimelineRow};
use crate::{Store, StoreError};

/// The most voters listed per answer. The counts cover everyone.
const VOTER_LIST_CAP: usize = 1000;

/// The most polls one [`Store::polls_ended_by_others`] read names.
const ENDED_POLLS_CAP: usize = 1000;

/// A poll with its votes counted, as clients see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    /// The start event, which votes and ends refer to.
    pub event_id: String,
    /// The room the poll is in.
    pub room_id: String,
    /// The question, after the latest valid edit.
    pub question: String,
    /// The answers, in the poll's order.
    pub answers: Vec<PollAnswer>,
    /// Whether results show while the poll is open. False for good once the
    /// start or any valid edit said so, even one that was later redacted.
    pub disclosed: bool,
    /// How many answers one person may pick.
    pub max_selections: u64,
    /// The answers this account's user has picked.
    pub my_answers: Vec<String>,
    /// How many people have a vote that counts.
    pub voter_count: u64,
    /// When the first valid end closed the poll, in milliseconds.
    pub closed_at: Option<i64>,
    /// The end that closed the poll. Any other end does not count.
    pub end_event_id: Option<String>,
    /// The root of the thread the poll was started in.
    pub thread_root: Option<String>,
    /// Undecryptable events that may be votes for this poll.
    pub undecryptable_count: i64,
}

/// One answer of a [`Poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollAnswer {
    /// The ID that votes name.
    pub id: String,
    /// Plain text.
    pub text: String,
    /// Votes for it. `None` while an undisclosed poll is open.
    pub count: Option<u64>,
    /// Who voted for it, by user ID and at most [`VOTER_LIST_CAP`]. Only from
    /// [`Store::poll`], and only for a disclosed poll.
    pub voters: Option<Vec<String>>,
}

/// A poll as closing it needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollToEnd {
    /// The poll, with every count, since closing it reveals them.
    pub poll: Poll,
    /// Whether an end from this account's user would count.
    pub may_end: bool,
}

/// How much of a poll a read gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// What a timeline row carries.
    Row,
    /// Also who voted for each answer, if the poll is disclosed.
    Voters,
    /// Every count, even an open undisclosed poll's.
    Closing,
}

/// Names a poll whose result may have changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollRef {
    /// The room the poll is in.
    pub room_id: String,
    /// The poll's start event.
    pub event_id: String,
}

/// Everything the tally needs for the polls started by the events `$2` of the
/// account `$1`. `$3` is the kinds that show results while the poll is open.
///
/// One statement, so the definition, the end and the votes come from one
/// snapshot. Each poll is a row with a NULL `voter`, followed by a row per
/// voter. The rules, in the order ADR 0155 section 2 gives them:
///
/// 1. Votes, ends and edits count only in the start's own room.
/// 2. The first valid end closes the poll: not redacted, and from the poll's
///    creator or someone who may redact other people's messages there.
/// 3. Redacted votes, and votes later than the close, are dropped.
/// 4. Only then is each sender's latest vote picked.
///
/// The caller streams the rows, so a poll with very many voters costs no memory.
static POLLS_SQL: LazyLock<String> = LazyLock::new(|| {
    let starts = sql_list(&poll::START_TYPES);
    let responses = sql_list(&poll::RESPONSE_TYPES);
    let ends = sql_list(&poll::END_TYPES);
    let latest_edit = latest_edit_lateral();
    let is_edit = is_edit_of("ke", "e");
    let [unstable_block, stable_block] = poll::START_BLOCKS;
    let refers_to = |event: &str, start: &str| {
        format!(
            "{event}.account_id = $1 AND {event}.room_id = {start}.room_id \
             AND {event}.relates_to->>'rel_type' = 'm.reference' \
             AND {event}.relates_to->>'event_id' = {start}.event_id \
             AND {event}.raw_event->>'state_key' IS NULL AND {event}.content IS NOT NULL"
        )
    };
    let (is_end, is_vote) = (refers_to("en", "e"), refers_to("v", "p"));
    let may_close = may_redact_others("en.sender", "en");
    let undecryptable = undecryptable_reference("u");
    let [start_redacted, end_redacted, vote_redacted, utd_redacted] =
        ["e", "en", "v", "u"].map(event_is_redacted);
    format!(
        "WITH polls AS MATERIALIZED ( \
             SELECT e.event_id, e.room_id, e.thread_root, e.content AS original, \
                    COALESCE(edit.new_content, e.content) AS content, \
                    EXISTS (SELECT 1 FROM events ke WHERE {is_edit} \
                        AND COALESCE(COALESCE(ke.content->'m.new_content'->'{unstable_block}', \
                                              ke.content->'m.new_content'->'{stable_block}') \
                                     ->>'kind', '') <> ALL($3)) AS edited_undisclosed, \
                    closing.origin_ts AS closed_at, closing.event_id AS end_event_id \
             FROM events e \
             {latest_edit} \
             LEFT JOIN LATERAL ( \
                 SELECT en.event_id, en.origin_ts FROM events en \
                 WHERE {is_end} AND en.event_type IN ({ends}) \
                   AND (en.sender = e.sender OR {may_close}) AND NOT {end_redacted} \
                 ORDER BY en.origin_ts, en.id LIMIT 1 \
             ) closing ON TRUE \
             WHERE e.account_id = $1 AND e.event_id = ANY($2) AND e.event_type IN ({starts}) \
               AND e.raw_event->>'state_key' IS NULL AND e.content IS NOT NULL \
               AND e.relates_to->>'rel_type' IS DISTINCT FROM 'm.replace' \
               AND NOT {start_redacted} \
         ), votes AS ( \
             SELECT DISTINCT ON (p.event_id, v.sender) \
                    p.event_id, v.sender, v.content, v.sender = ac.user_id AS is_me \
             FROM polls p \
             JOIN events v ON {is_vote} AND v.event_type IN ({responses}) \
             JOIN accounts ac ON ac.account_id = $1 \
             WHERE (p.closed_at IS NULL OR v.origin_ts <= p.closed_at) AND NOT {vote_redacted} \
             ORDER BY p.event_id, v.sender, v.origin_ts DESC, v.id DESC \
         ) \
         SELECT p.event_id, NULL::text AS voter, p.content, false AS is_me, \
                p.room_id, p.thread_root, p.original, p.edited_undisclosed, \
                p.closed_at, p.end_event_id, \
                (SELECT COUNT(*) FROM events u \
                 WHERE u.account_id = $1 AND u.room_id = p.room_id AND {undecryptable} \
                   AND u.raw_event->'content'->'m.relates_to'->>'event_id' = p.event_id \
                   AND (p.closed_at IS NULL OR u.origin_ts <= p.closed_at) \
                   AND NOT {utd_redacted}) AS undecryptable_count \
         FROM polls p \
         UNION ALL \
         SELECT event_id, sender, content, is_me, NULL, NULL, NULL, NULL, NULL, NULL, NULL \
         FROM votes \
         ORDER BY event_id, voter NULLS FIRST"
    )
});

/// Whether `u` is an undecryptable event that refers to another one, which may
/// make it a vote. Matches the predicate of `events_utd_reference_idx`, so the
/// length bound has to stay: the index cannot hold longer IDs.
fn undecryptable_reference(u: &str) -> String {
    format!(
        "{u}.content IS NULL AND {u}.event_type = 'm.room.encrypted' \
         AND {u}.raw_event->'content'->'m.relates_to'->>'rel_type' = 'm.reference' \
         AND octet_length({u}.raw_event->'content'->'m.relates_to'->>'event_id') <= 255"
    )
}

/// A poll being counted.
struct Counting {
    poll: Poll,
    tally: Tally,
    reading: Reading,
    /// Per answer, when the caller asked who voted and the poll shows it.
    voters: Option<Vec<Vec<String>>>,
}

impl Counting {
    /// `None` when neither the start nor an edit of it is a well-formed poll.
    fn from_row(row: &PgRow, reading: Reading) -> Result<Option<Self>, sqlx_core::Error> {
        let event_id: String = row.try_get("event_id")?;
        let content: Value = row.try_get("content")?;
        let Some(definition) = Definition::parse(&content) else {
            tracing::debug!(event_id, "poll start is not a well-formed poll");
            return Ok(None);
        };
        let original: Value = row.try_get("original")?;
        let disclosed =
            poll::is_disclosed(&original) && !row.try_get::<bool, _>("edited_undisclosed")?;
        let tally = Tally::new(&definition);
        Ok(Some(Self {
            tally,
            reading,
            voters: (reading == Reading::Voters && disclosed)
                .then(|| vec![Vec::new(); definition.answers.len()]),
            poll: Poll {
                event_id,
                room_id: row.try_get("room_id")?,
                question: definition.question,
                answers: definition
                    .answers
                    .into_iter()
                    .map(|answer| PollAnswer {
                        id: answer.id,
                        text: answer.text,
                        count: None,
                        voters: None,
                    })
                    .collect(),
                disclosed,
                max_selections: definition.max_selections,
                my_answers: Vec::new(),
                voter_count: 0,
                closed_at: row.try_get("closed_at")?,
                end_event_id: row.try_get("end_event_id")?,
                thread_root: row.try_get("thread_root")?,
                undecryptable_count: row.try_get("undecryptable_count")?,
            },
        }))
    }

    fn add_vote(&mut self, voter: String, is_me: bool, content: &Value) {
        let picked = self.tally.add(content);
        if is_me {
            self.poll.my_answers = picked
                .iter()
                .map(|&index| self.poll.answers[index].id.clone())
                .collect();
        }
        if let Some(voters) = &mut self.voters {
            for index in picked {
                if voters[index].len() < VOTER_LIST_CAP {
                    voters[index].push(voter.clone());
                }
            }
        }
    }

    fn finish(self) -> Poll {
        let mut poll = self.poll;
        poll.voter_count = self.tally.voter_count();
        // An undisclosed poll's counts are left out until it closes, so no
        // client can show them early by mistake (ADR 0155 section 4).
        if poll.disclosed || poll.closed_at.is_some() || self.reading == Reading::Closing {
            for (answer, count) in poll.answers.iter_mut().zip(self.tally.counts()) {
                answer.count = Some(*count);
            }
        }
        if let Some(voters) = self.voters {
            for (answer, voters) in poll.answers.iter_mut().zip(voters) {
                answer.voters = Some(voters);
            }
        }
        poll
    }
}

impl Store {
    /// The poll started by `event_id`, with who voted for each answer when it is
    /// disclosed. `None` when there is no such poll to show: the event is
    /// unknown, not a poll start, not decrypted, or redacted.
    pub async fn poll(&self, account_id: Uuid, event_id: &str) -> Result<Option<Poll>, StoreError> {
        let mut polls = self
            .read_polls(account_id, &[event_id.to_owned()], Reading::Voters)
            .await?;
        Ok(polls.remove(event_id))
    }

    /// The poll started by `event_id` for this account to close, and whether it
    /// may: the rule that decides which ends count (ADR 0155 section 2). `None`
    /// as for [`Store::poll`].
    pub async fn poll_to_end(
        &self,
        account_id: Uuid,
        event_id: &str,
    ) -> Result<Option<PollToEnd>, StoreError> {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            let may_close = may_redact_others("ac.user_id", "e");
            format!(
                "SELECT e.sender = ac.user_id OR {may_close} FROM events e \
                 JOIN accounts ac ON ac.account_id = e.account_id \
                 WHERE e.account_id = $1 AND e.event_id = $2"
            )
        });
        let mut polls = self
            .read_polls(account_id, &[event_id.to_owned()], Reading::Closing)
            .await?;
        let Some(poll) = polls.remove(event_id) else {
            return Ok(None);
        };
        let may_end: Option<bool> = sqlx_core::query_scalar::query_scalar(&SQL)
            .bind(account_id)
            .bind(event_id)
            .fetch_optional(&self.read_pool)
            .await?;
        Ok(Some(PollToEnd {
            poll,
            may_end: may_end.unwrap_or(false),
        }))
    }

    async fn read_polls(
        &self,
        account_id: Uuid,
        starts: &[String],
        reading: Reading,
    ) -> Result<HashMap<String, Poll>, StoreError> {
        let mut polls = HashMap::new();
        let mut current: Option<Counting> = None;
        let mut rows = sqlx_core::query::query::<Postgres>(&POLLS_SQL)
            .bind(account_id)
            .bind(starts)
            .bind(&poll::DISCLOSED_KINDS[..])
            .fetch(&self.read_pool);
        while let Some(row) = rows.try_next().await? {
            match row.try_get::<Option<String>, _>("voter")? {
                None => {
                    let next = Counting::from_row(&row, reading)?;
                    if let Some(done) = std::mem::replace(&mut current, next) {
                        polls.insert(done.poll.event_id.clone(), done.finish());
                    }
                }
                Some(voter) => {
                    // The votes of a malformed poll follow it, with nothing to
                    // count them against.
                    if let Some(counting) = &mut current {
                        let content: Value = row.try_get("content")?;
                        counting.add_vote(voter, row.try_get("is_me")?, &content);
                    }
                }
            }
        }
        if let Some(done) = current {
            polls.insert(done.poll.event_id.clone(), done.finish());
        }
        Ok(polls)
    }

    /// Fill [`TimelineRow::poll`] on the start and end rows of one page, with
    /// one query, and none when the page has no such row. An end whose start is
    /// in another room, redacted, missing or not decrypted gets no poll.
    pub(crate) async fn attach_polls(
        &self,
        account_id: Uuid,
        rows: &mut [TimelineRow],
    ) -> Result<(), StoreError> {
        let mut starts: Vec<String> = rows
            .iter()
            .filter_map(described_poll)
            .map(str::to_owned)
            .collect();
        starts.sort_unstable();
        starts.dedup();
        if starts.is_empty() {
            return Ok(());
        }
        let polls = self.read_polls(account_id, &starts, Reading::Row).await?;
        for row in rows {
            row.poll = described_poll(row)
                .and_then(|start| polls.get(start))
                .filter(|poll| poll.room_id == row.room_id)
                .cloned();
        }
        Ok(())
    }

    pub(crate) async fn with_polls(
        &self,
        account_id: Uuid,
        mut rows: Vec<TimelineRow>,
    ) -> Result<Vec<TimelineRow>, StoreError> {
        self.attach_polls(account_id, &mut rows).await?;
        Ok(rows)
    }

    pub(crate) async fn with_poll(
        &self,
        account_id: Uuid,
        row: Option<TimelineRow>,
    ) -> Result<Option<TimelineRow>, StoreError> {
        let Some(mut row) = row else {
            return Ok(None);
        };
        self.attach_polls(account_id, std::slice::from_mut(&mut row))
            .await?;
        Ok(Some(row))
    }

    /// The stored polls whose result the stored events `event_ids` may have
    /// changed: a start or an edit of one, a vote, an end, an undecryptable
    /// event that refers to a poll or any event it decrypted into, or a
    /// redaction of one of those (ADR 0155 section 6).
    ///
    /// The undecryptable event's reference is read from its envelope, since the
    /// decrypted event may not repeat it. This errs toward naming a poll: a
    /// redaction that is not allowed still names its target's.
    pub async fn polls_affected_by(
        &self,
        account_id: Uuid,
        event_ids: &[String],
    ) -> Result<Vec<PollRef>, StoreError> {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            let starts = sql_list(&poll::START_TYPES);
            format!(
                "WITH touched AS ( \
                     SELECT ev.* FROM events ev \
                     WHERE ev.account_id = $1 AND ev.event_id = ANY($2) \
                     UNION ALL \
                     SELECT target.* FROM events redaction \
                     JOIN events target ON target.account_id = redaction.account_id \
                       AND target.event_id = redaction.redacts \
                       AND target.room_id = redaction.room_id \
                     WHERE redaction.account_id = $1 AND redaction.event_id = ANY($2) \
                       AND redaction.event_type = 'm.room.redaction' \
                 ) \
                 SELECT DISTINCT e.room_id, e.event_id FROM touched t \
                 CROSS JOIN LATERAL (VALUES \
                     (t.event_id), \
                     (CASE WHEN t.relates_to->>'rel_type' IN ('m.reference', 'm.replace') \
                           THEN t.relates_to->>'event_id' END), \
                     (CASE WHEN t.raw_event->'content'->'m.relates_to'->>'rel_type' = 'm.reference' \
                           THEN t.raw_event->'content'->'m.relates_to'->>'event_id' END) \
                 ) AS named(event_id) \
                 JOIN events e ON e.account_id = $1 AND e.event_id = named.event_id \
                   AND e.room_id = t.room_id AND e.event_type IN ({starts}) \
                   AND e.relates_to->>'rel_type' IS DISTINCT FROM 'm.replace'"
            )
        });
        let rows = sqlx_core::query_as::query_as(&SQL)
            .bind(account_id)
            .bind(event_ids)
            .fetch_all(&self.read_pool)
            .await?;
        Ok(poll_refs(rows))
    }

    /// The polls in a room with an end from someone other than their creator. A
    /// change to the room's power levels can make that end valid, or stop it
    /// being valid.
    ///
    /// Newest end first. A room with more than [`ENDED_POLLS_CAP`] of them gets
    /// the newest ones and a warning.
    pub async fn polls_ended_by_others(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Vec<PollRef>, StoreError> {
        static SQL: LazyLock<String> = LazyLock::new(|| {
            let starts = sql_list(&poll::START_TYPES);
            let ends = sql_list(&poll::END_TYPES);
            format!(
                "SELECT e.room_id, e.event_id FROM events en \
                 JOIN events e ON e.account_id = en.account_id AND e.room_id = en.room_id \
                   AND e.event_id = en.relates_to->>'event_id' AND e.event_type IN ({starts}) \
                 WHERE en.account_id = $1 AND en.room_id = $2 AND en.event_type IN ({ends}) \
                   AND en.relates_to->>'rel_type' = 'm.reference' AND en.sender <> e.sender \
                 GROUP BY e.room_id, e.event_id \
                 ORDER BY max(en.origin_ts) DESC, e.event_id \
                 LIMIT {ENDED_POLLS_CAP} + 1"
            )
        });
        let mut rows = sqlx_core::query_as::query_as(&SQL)
            .bind(account_id)
            .bind(room_id)
            .fetch_all(&self.read_pool)
            .await?;
        // The extra row only shows that there are more.
        if rows.len() > ENDED_POLLS_CAP {
            rows.truncate(ENDED_POLLS_CAP);
            tracing::warn!(%account_id, room_id, cap = ENDED_POLLS_CAP, "too many polls ended by someone else to name them all; clients may show an old state for the oldest");
        }
        Ok(poll_refs(rows))
    }
}

fn poll_refs(rows: Vec<(String, String)>) -> Vec<PollRef> {
    rows.into_iter()
        .map(|(room_id, event_id)| PollRef { room_id, event_id })
        .collect()
}

/// The start event of the poll a timeline row describes: the row itself, or the
/// start an end refers to. `None` for a redacted row and any other row.
fn described_poll(row: &TimelineRow) -> Option<&str> {
    if row.redaction_event_id.is_some() || row.state_key.is_some() {
        return None;
    }
    let relation = |key: &str| row.relates_to.as_ref()?.get(key)?.as_str();
    if poll::is_start(&row.event_type) && relation("rel_type") != Some("m.replace") {
        return Some(&row.event_id);
    }
    if poll::is_end(&row.event_type) && relation("rel_type") == Some("m.reference") {
        return relation("event_id");
    }
    None
}
