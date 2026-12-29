//! Shared room and redaction predicates for timeline and media reads.

use axon_core::poll;
use sqlx_core::transaction::Transaction;
use sqlx_postgres::Postgres;
use std::{future::Future, time::Duration};
use uuid::Uuid;

use crate::events::sql_list;
use crate::StoreError;

pub(crate) async fn media_authorization<T>(
    source: &str,
    operation: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    tokio::time::timeout(Duration::from_secs(10), operation)
        .await
        .map_err(|_| {
            StoreError::Sqlx(sqlx_core::Error::Protocol(format!(
                "{source} authorization deadline exceeded"
            )))
        })?
}

// Stable across binaries: changing this seed would split the lock namespace.
const REDACTION_SCOPE_LOCK_NAMESPACE: i64 = 895;

/// Serialize event and authority-state writes in one account/room. Take the
/// transaction lock in its own statement so the following write gets a fresh
/// READ COMMITTED snapshot after any wait. Otherwise two concurrent statements
/// can each miss the other's event/state and permanently lose the proof.
/// Acquire this scope lock before event/state rows or proof rows to keep lock
/// ordering consistent. The pool's statement/lock deadlines bound acquisition;
/// commit/drop releases it.
pub(crate) async fn lock_redaction_scope(
    tx: &mut Transaction<'_, Postgres>,
    account_id: Uuid,
    room_id: &str,
) -> Result<(), StoreError> {
    sqlx_core::query::query("SELECT pg_advisory_xact_lock(hashtextextended($1, $2))")
        .bind(format!("{account_id}:{room_id}"))
        .bind(REDACTION_SCOPE_LOCK_NAMESPACE)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Capture newly provable redactions of any event type after authority state
/// arrives. Existing evidence is append-only: a later demotion never revokes it.
/// Returns the redacted events that may have counted toward a poll.
pub(crate) fn capture_room_redaction_proofs() -> String {
    let valid = redaction_with_current_authority("redaction", "target");
    let poll_types = [poll::START_TYPES, poll::RESPONSE_TYPES, poll::END_TYPES].concat();
    let poll_types = sql_list(&poll_types);
    format!(
        "WITH proven AS ( \
         INSERT INTO event_redaction_proofs (account_id,room_id,redaction_event_id,target_event_id) \
         SELECT redaction.account_id,redaction.room_id,redaction.event_id,target.event_id \
         FROM events redaction JOIN events target \
           ON target.account_id=redaction.account_id AND target.event_id=redaction.redacts \
         WHERE redaction.account_id=$1 AND redaction.room_id=$2 \
           AND redaction.event_type='m.room.redaction' \
           AND NOT EXISTS (SELECT 1 FROM event_redaction_proofs proof \
             WHERE proof.account_id=redaction.account_id AND proof.redaction_event_id=redaction.event_id) \
           AND {valid} ON CONFLICT DO NOTHING RETURNING account_id,target_event_id \
         ), affected AS ( \
           SELECT target.account_id,target.event_id,target.event_type,target.relates_to FROM proven \
           JOIN events target ON target.account_id=proven.account_id AND target.event_id=proven.target_event_id \
         ), queued AS ( \
           INSERT INTO search_outbox (account_id,event_id) \
           SELECT account_id,event_id FROM affected UNION \
           SELECT account_id,relates_to->>'event_id' FROM affected \
           WHERE relates_to->>'event_id' IS NOT NULL \
         ) SELECT event_id FROM affected WHERE event_type IN ('m.room.encrypted', {poll_types})"
    )
}

/// Delivery alone is not proof a redaction applies (room versions 3+).
/// Match the room, then accept SDK-pruned evidence, same-server authority,
/// or cached permission to redact others' events, as state repair does.
/// Aliases are compile-time SQL identifiers, never external input.
pub(crate) fn redaction_with_current_authority(redaction: &str, target: &str) -> String {
    let identity = redaction_identity(redaction, target);
    let immutable = immutable_redaction_authority(redaction, target);
    let power = may_redact_others(&format!("{redaction}.sender"), target);
    format!("{identity} AND ({immutable} OR {power})")
}

/// Whether the user `sender` may currently redact other people's events in the
/// room of `scope`, a relation with `account_id` and `room_id`: enough power, or
/// a creator whose power is implicit. Both are SQL expressions fixed at compile
/// time. Unlike [`redaction_with_current_authority`] this says nothing about
/// being on the same homeserver, so it is also the rule for who may close
/// someone else's poll (ADR 0155 section 2).
pub(crate) fn may_redact_others(sender: &str, scope: &str) -> String {
    let sender_level = power_number(&format!("COALESCE(power.content#>ARRAY['users',{sender}], power.content->'users_default','0'::jsonb)"));
    let redact_level = power_number("COALESCE(power.content->'redact','50'::jsonb)");
    format!(
        "(EXISTS (SELECT 1 FROM room_state power \
                 WHERE power.account_id = {scope}.account_id AND power.room_id = {scope}.room_id \
                   AND power.event_type = 'm.room.power_levels' AND power.state_key = '' \
                   AND power.redacted IS DISTINCT FROM true \
                   AND {sender_level} >= {redact_level}) \
             OR EXISTS (SELECT 1 FROM room_state creation \
                 WHERE creation.account_id={scope}.account_id AND creation.room_id={scope}.room_id \
                   AND creation.event_type='m.room.create' AND creation.state_key='' \
                   AND creation.redacted IS DISTINCT FROM true \
                   AND ((creation.content->>'room_version'='12' AND \
                       (creation.sender={sender} OR (jsonb_typeof(creation.content->'additional_creators')='array' \
                         AND creation.content->'additional_creators' ? {sender}))) \
                     OR (COALESCE(creation.content->>'creator',creation.sender)={sender} \
                       AND NOT EXISTS (SELECT 1 FROM room_state levels \
                           WHERE levels.account_id={scope}.account_id AND levels.room_id={scope}.room_id \
                             AND levels.event_type='m.room.power_levels' AND levels.state_key='')))))"
    )
}

/// Authority that was proven during persistence stays proven after a
/// moderator is demoted. Rechecking current power on every read would expose
/// redacted content again. Same-server and SDK-pruned evidence are immutable.
pub(crate) fn redaction_matches(redaction: &str, target: &str) -> String {
    let identity = redaction_identity(redaction, target);
    let immutable = immutable_redaction_authority(redaction, target);
    format!(
        "{identity} AND ({immutable} \
           OR EXISTS (SELECT 1 FROM event_redaction_proofs proof \
             WHERE proof.account_id={target}.account_id AND proof.room_id={target}.room_id \
               AND proof.redaction_event_id={redaction}.event_id AND proof.target_event_id={target}.event_id))"
    )
}

fn redaction_identity(redaction: &str, target: &str) -> String {
    format!(
        "{redaction}.account_id={target}.account_id AND {redaction}.room_id={target}.room_id \
        AND {redaction}.event_type='m.room.redaction' AND {redaction}.redacts={target}.event_id"
    )
}

fn immutable_redaction_authority(redaction: &str, target: &str) -> String {
    format!(
        "{target}.raw_event#>>'{{unsigned,redacted_because,event_id}}'={redaction}.event_id \
        OR ({redaction}.sender LIKE '@%:%' AND {target}.sender LIKE '@%:%' \
            AND substring({redaction}.sender FROM position(':' IN {redaction}.sender)+1) \
              = substring({target}.sender FROM position(':' IN {target}.sender)+1))"
    )
}

/// `ins` is the event INSERT/UPDATE's RETURNING relation. Capture evidence for
/// either arrival order in that same statement, so a crash cannot lose it.
pub(crate) fn capture_redaction_proofs() -> String {
    let valid = redaction_with_current_authority("redaction", "target");
    let columns = "redaction.account_id,redaction.room_id,redaction.event_id,target.event_id";
    format!(
        "INSERT INTO event_redaction_proofs (account_id,room_id,redaction_event_id,target_event_id) \
         SELECT {columns} FROM ins redaction CROSS JOIN events target WHERE {valid} \
         UNION ALL \
         SELECT {columns} FROM events redaction CROSS JOIN ins target WHERE {valid} \
         ON CONFLICT DO NOTHING"
    )
}

/// JSON numeric values are already validated by PostgreSQL; bounded integer
/// strings preserve legacy room power levels without allowing arbitrary casts.
fn power_number(value: &str) -> String {
    format!(
        "(CASE WHEN jsonb_typeof({value})='number' THEN ({value}::text)::numeric \
        WHEN jsonb_typeof({value})='string' AND ({value}#>>'{{}}') ~ '^-?[0-9]{{1,16}}$' \
        THEN ({value}#>>'{{}}')::numeric END)"
    )
}

pub(crate) fn event_is_redacted(target: &str) -> String {
    let matches = redaction_matches("redaction", target);
    format!("EXISTS (SELECT 1 FROM events redaction WHERE {matches})")
}

/// Missing membership follows the established get_event_if_joined behavior.
pub(crate) fn media_room_is_visible(target: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM room_state membership \
         WHERE membership.account_id = {target}.account_id AND membership.room_id = {target}.room_id \
           AND membership.event_type = 'm.room.member' \
           AND membership.state_key = (SELECT user_id FROM accounts WHERE account_id = {target}.account_id) \
           AND membership.content->>'membership' IN ('leave', 'ban'))"
    )
}

/// The active account's own unredacted join tuple, keyed by its Matrix user ID.
/// Use a room expression for a point lookup or omit it to enumerate joined rooms.
pub(crate) fn active_join_memberships(account: &str, room: Option<&str>) -> String {
    let room_filter = room.map_or_else(String::new, |room| {
        format!(" AND membership.room_id = {room}")
    });
    format!(
        "SELECT membership.room_id, membership.event_id FROM room_state membership \
         WHERE membership.account_id = {account}{room_filter} \
           AND membership.event_type = 'm.room.member' \
           AND membership.state_key = (SELECT user_id FROM accounts WHERE account_id = {account} AND state = 'active') \
           AND membership.content->>'membership' = 'join' AND membership.redacted IS DISTINCT FROM true"
    )
}
