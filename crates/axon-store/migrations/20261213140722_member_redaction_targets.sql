-- Repair follows redactions to current member tuples. Neither the live
-- target check nor restart recovery enumerates the room's member list.
-- Both partial indexes build transactionally before sync starts.
CREATE INDEX room_state_member_redaction_target
    ON room_state (account_id, room_id, event_id)
    WHERE event_type = 'm.room.member' AND redacted IS DISTINCT FROM true;

CREATE INDEX events_room_redactions
    ON events (account_id, room_id, id)
    WHERE event_type = 'm.room.redaction' AND redacts IS NOT NULL;
