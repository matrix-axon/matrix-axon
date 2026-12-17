//! Mark a room as a direct message, or not (ADR 0103): edits to the
//! account's `m.direct` map, which lists rooms under the users they are with.
//!
//! `m.direct` is one account-data value for the whole account, and Matrix has
//! no way to change part of it, so every edit rewrites every other room's
//! entry. matrix-sdk's `Room::set_is_direct` edits the copy sync last
//! delivered, which undoes any change made since. The edits here start from
//! the homeserver's current map instead, and change the raw JSON, so an entry
//! Axon cannot parse is written back as it was.
//!
//! Axon's own edits take turns under a per-account lock. What remains is the
//! moment between the read and the write, when another client's edit can be
//! lost; Matrix offers no conditional write to close it.

use matrix_sdk::ruma::events::{AnyGlobalAccountDataEventContent, GlobalAccountDataEventType};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedUserId, RoomId};
use matrix_sdk::{Client, Room, RoomMemberships};
use serde_json::{Map, Value};

use crate::error::GatewayError;
use crate::gateway::map_sdk_err;

/// The most other members a room can have and still be marked as a direct
/// message. The room is listed once under each of them, in a value every
/// client of the account downloads whole.
const MAX_DIRECT_MEMBERS: usize = 100;

/// Make `room` a direct message or not on the homeserver, and return the
/// `m.direct` content now there. Writes nothing when it already is as asked.
/// The caller holds the account's `m.direct` lock.
pub(crate) async fn set(room: &Room, direct: bool) -> Result<Value, GatewayError> {
    let client = room.client();
    let current = fetch(&client).await?;
    let room_id = room.room_id();
    let edited = match (direct, lists(&current, room_id)) {
        (true, true) | (false, false) => return Ok(Value::Object(current)),
        (true, false) => with_room(current, room_id, &other_members(room).await?),
        (false, true) => without_room(current, room_id),
    };
    let content = Value::Object(edited);
    let raw = Raw::new(&content)
        .map_err(|err| GatewayError::Invalid(format!("m.direct: {err}")))?
        .cast_unchecked::<AnyGlobalAccountDataEventContent>();
    client
        .account()
        .set_account_data_raw(GlobalAccountDataEventType::Direct, raw)
        .await
        .map_err(map_sdk_err)?;
    Ok(content)
}

/// The homeserver's current map; empty when the account has none.
async fn fetch(client: &Client) -> Result<Map<String, Value>, GatewayError> {
    let Some(raw) = client
        .account()
        .fetch_account_data(GlobalAccountDataEventType::Direct)
        .await
        .map_err(map_sdk_err)?
    else {
        return Ok(Map::new());
    };
    // Refuse rather than replace something that is not a map.
    serde_json::from_str(raw.json().get())
        .map_err(|err| GatewayError::Upstream(format!("m.direct is not a JSON object: {err}")))
}

/// Who `room` is a direct message with: everyone else joined or invited, as
/// matrix-sdk and Element X record it. A room with nobody else is listed
/// under the account's own user, as Element Web does, because a room listed
/// under nobody is not in the map at all.
async fn other_members(room: &Room) -> Result<Vec<OwnedUserId>, GatewayError> {
    let too_many = |others: u64| {
        GatewayError::Invalid(format!(
            "a direct message can have at most {MAX_DIRECT_MEMBERS} other members; this room has {others}"
        ))
    };
    // From the room summary, before fetching a large room's member list.
    let others = room.active_members_count().saturating_sub(1);
    if others > MAX_DIRECT_MEMBERS as u64 {
        return Err(too_many(others));
    }
    let own = room.own_user_id();
    let mut others: Vec<OwnedUserId> = room
        .members(RoomMemberships::ACTIVE)
        .await
        .map_err(map_sdk_err)?
        .iter()
        .map(|member| member.user_id().to_owned())
        .filter(|user_id| user_id != own)
        .collect();
    if others.len() > MAX_DIRECT_MEMBERS {
        return Err(too_many(others.len() as u64));
    }
    if others.is_empty() {
        others.push(own.to_owned());
    }
    Ok(others)
}

fn names(entry: &Value, room_id: &RoomId) -> bool {
    entry.as_str() == Some(room_id.as_str())
}

/// Whether any user's list has the room, which is what `RoomDto.is_direct`
/// reports.
fn lists(map: &Map<String, Value>, room_id: &RoomId) -> bool {
    map.values()
        .filter_map(Value::as_array)
        .flatten()
        .any(|entry| names(entry, room_id))
}

/// `map` with the room added under each of `users`.
fn with_room(
    mut map: Map<String, Value>,
    room_id: &RoomId,
    users: &[OwnedUserId],
) -> Map<String, Value> {
    for user_id in users {
        let rooms = map
            .entry(user_id.as_str())
            .or_insert_with(|| Value::Array(Vec::new()));
        match rooms {
            Value::Array(rooms) => rooms.push(room_id.as_str().into()),
            // Not a list of rooms, so no client can be reading one from it.
            other => *other = Value::Array(vec![room_id.as_str().into()]),
        }
    }
    map
}

/// `map` without the room. A user whose only room it was is dropped; every
/// other entry is kept as it is.
fn without_room(mut map: Map<String, Value>, room_id: &RoomId) -> Map<String, Value> {
    map.retain(|_, rooms| {
        let Value::Array(rooms) = rooms else {
            return true;
        };
        let before = rooms.len();
        rooms.retain(|entry| !names(entry, room_id));
        rooms.len() == before || !rooms.is_empty()
    });
    map
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::{room_id, user_id};
    use serde_json::json;

    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        let Value::Object(map) = value else {
            panic!("not an object")
        };
        map
    }

    #[test]
    fn adding_keeps_every_other_entry() {
        let before = map(json!({
            "@alice:hs": ["!one:hs"],
            "@odd:hs": "not a list",
            "@bob:hs": { "also": "not a list" },
            "@numbers:hs": [1, "!two:hs"],
        }));
        let room = room_id!("!dm:hs");
        assert!(!lists(&before, room));
        let after = with_room(
            before,
            room,
            &[
                user_id!("@alice:hs").to_owned(),
                user_id!("@bob:hs").to_owned(),
                user_id!("@carol:hs").to_owned(),
            ],
        );
        assert!(lists(&after, room));
        assert_eq!(
            Value::Object(after),
            json!({
                "@alice:hs": ["!one:hs", "!dm:hs"],
                "@odd:hs": "not a list",
                "@bob:hs": ["!dm:hs"],
                "@carol:hs": ["!dm:hs"],
                "@numbers:hs": [1, "!two:hs"],
            })
        );
    }

    #[test]
    fn removing_takes_every_mention_and_drops_only_lists_it_emptied() {
        let before = map(json!({
            "@alice:hs": ["!dm:hs", "!one:hs", "!dm:hs"],
            "@bob:hs": ["!dm:hs"],
            "@empty:hs": [],
            "@odd:hs": "!dm:hs",
        }));
        let room = room_id!("!dm:hs");
        let after = without_room(before, room);
        assert!(!lists(&after, room));
        assert_eq!(
            Value::Object(after),
            json!({
                "@alice:hs": ["!one:hs"],
                "@empty:hs": [],
                "@odd:hs": "!dm:hs",
            })
        );
    }
}
