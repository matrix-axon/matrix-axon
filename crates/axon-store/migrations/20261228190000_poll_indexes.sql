-- Indexes for reading polls (ADR 0155).

-- Poll ends, for placing the end of a threaded poll in its thread and for
-- finding the polls a power-level change may reopen or close. Few events are
-- poll ends, so this stays small.
CREATE INDEX events_poll_end_idx
    ON events (account_id, room_id, origin_ts DESC, id DESC)
    WHERE event_type IN ('org.matrix.msc3381.poll.end', 'm.poll.end');

-- Undecryptable events that refer to another event, by that event. Such an
-- event may be a vote, and `relates_to` is empty until it is decrypted, so the
-- reference is only in the envelope. The length bound keeps a sender-controlled
-- ID below PostgreSQL's B-tree row limit; a longer one is no valid event ID.
CREATE INDEX events_utd_reference_idx
    ON events (account_id, (raw_event->'content'->'m.relates_to'->>'event_id'))
    WHERE content IS NULL AND event_type = 'm.room.encrypted'
      AND raw_event->'content'->'m.relates_to'->>'rel_type' = 'm.reference'
      AND octet_length(raw_event->'content'->'m.relates_to'->>'event_id') <= 255;
