-- Live write repairs page from the live end until these specific events exist.
-- A stable batch ID makes reimport from the SDK's local journal idempotent.
ALTER TABLE room_timeline_gaps
    DROP CONSTRAINT room_timeline_gaps_origin_check,
    ADD CONSTRAINT room_timeline_gaps_origin_check
        CHECK (origin IN ('limited', 'lag_probe', 'token_rejected', 'live_write')),
    ADD COLUMN repair_batch_id UUID,
    ADD COLUMN repair_event_ids TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN repair_pages_in_attempt INTEGER NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX room_timeline_gaps_repair_batch_idx
    ON room_timeline_gaps (account_id, room_id, repair_batch_id)
    WHERE repair_batch_id IS NOT NULL;
