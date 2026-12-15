//! ADR 0137. Bound the whole response, including departed users, before
//! constructing profile rows. Reject a malformed or ambiguous list as a unit.
use std::{collections::HashSet, time::Duration};

use axon_store::{DetailOutcome, SnapshotMember};
use matrix_sdk::ruma::{OwnedEventId, OwnedUserId, UInt};
use serde::{de::SeqAccess, Deserialize, Deserializer};
use serde_json::value::RawValue;

use super::{answer, failure, ms};

pub(super) const MEMBERS_TTL: Duration = Duration::from_secs(3600);
pub(super) const MEMBERS_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_MEMBERS_RESPONSE_BYTES: usize = 10 * 1024 * 1024;
const MAX_SNAPSHOT_ENTRIES: usize = 20_000;

#[derive(Deserialize)]
struct Response<'a> {
    #[serde(borrow, deserialize_with = "bounded_chunk")]
    chunk: Option<Vec<&'a RawValue>>,
}

// Borrow slices of the bounded byte buffer. In particular, a response of
// millions of nulls must never allocate millions of serde_json::Values.
fn bounded_chunk<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<&'de RawValue>>, D::Error> {
    struct Chunk;
    impl<'de> serde::de::Visitor<'de> for Chunk {
        type Value = Option<Vec<&'de RawValue>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a Matrix member list")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::new();
            while let Some(raw) = seq.next_element::<&RawValue>()? {
                if entries.len() == MAX_SNAPSHOT_ENTRIES {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    return Ok(None);
                }
                entries.push(raw);
            }
            Ok(Some(entries))
        }
    }
    d.deserialize_seq(Chunk)
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    state_key: OwnedUserId,
    sender: OwnedUserId,
    event_id: OwnedEventId,
    origin_server_ts: UInt,
    content: Content,
    unsigned: Option<Unsigned>,
}

#[derive(Deserialize)]
struct Content {
    membership: String,
    #[serde(default, deserialize_with = "profile_string")]
    displayname: Option<String>,
    #[serde(default, deserialize_with = "profile_string")]
    avatar_url: Option<String>,
}

// Match the lazy projection's string-only profile fields. Borrow the
// raw JSON so even a large object or array can be skipped without building
// a value tree. PostgreSQL text also cannot store a NUL.
fn profile_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let raw = <&RawValue>::deserialize(d)?.get();
    if !raw.starts_with('"') {
        return Ok(None);
    }
    Ok(serde_json::from_str::<String>(raw)
        .ok()
        .filter(|value| !value.contains('\0')))
}

#[derive(Deserialize)]
struct Unsigned {
    redacted_because: Option<Box<RawValue>>,
}

pub(super) fn parse(body: &[u8]) -> DetailOutcome {
    let invalid = || failure("invalid_response", None);
    let Ok(response) = serde_json::from_slice::<Response<'_>>(body) else {
        return invalid();
    };
    let Some(chunk) = response.chunk else {
        return answer("too_large", None, MEMBERS_TTL);
    };
    let mut rows = Vec::with_capacity(chunk.len());
    let mut users = HashSet::new();
    let mut events = HashSet::new();
    for raw in chunk {
        let Ok(event) = serde_json::from_str::<Event>(raw.get()) else {
            return invalid();
        };
        let content = event.content;
        if event.kind != "m.room.member"
            || !matches!(
                content.membership.as_str(),
                "join" | "invite" | "knock" | "ban" | "leave"
            )
            || !users.insert(event.state_key.clone())
            || !events.insert(event.event_id.clone())
        {
            return invalid();
        }
        let departed = content.membership == "leave";
        let redacted = event.unsigned.is_some_and(|u| u.redacted_because.is_some());
        let retain = !departed && !redacted;
        let row = SnapshotMember {
            state_key: event.state_key.to_string(),
            sender: (!departed).then(|| event.sender.to_string()),
            event_id: event.event_id.to_string(),
            origin_ts: u64::from(event.origin_server_ts) as i64,
            membership: content.membership,
            redacted,
            display_name: content.displayname.filter(|_| retain),
            avatar_url: content.avatar_url.filter(|_| retain),
        };
        // PostgreSQL text cannot represent NUL.
        if [
            Some(&row.state_key),
            Some(&row.event_id),
            row.sender.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|v| v.contains('\0'))
        {
            return invalid();
        }
        rows.push(row);
    }
    DetailOutcome::Members {
        rows,
        ttl_ms: ms(MEMBERS_TTL),
    }
}
