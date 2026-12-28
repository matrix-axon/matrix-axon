-- Where each room's live sync has reached, so that a hole is read back in the
-- order the homeserver received its events (ADR 0140, #1150).
--
-- A federated event can reach the homeserver days after it was sent. Sync
-- delivers it as new, but `/messages` lists it among the old events around it,
-- below history Axon already stored. A walk that stops at stored history never
-- reaches one that arrived inside a hole.
--
-- `room_sync_markers.token` is the `prev_batch` of a recent response for the
-- room, always a live-stream token. Every event the homeserver received up to
-- it was delivered by an earlier response, or lies in a hole that already has a
-- `room_timeline_gaps` row. An older token than the newest one is always safe:
-- it only makes a walk re-read more. So markers are written in batches, and a
-- crash may lose the latest.
--
-- Rows go with the account (ON DELETE CASCADE), with a purged room
-- (`purge_room`, under the same preserve guard as `room_backfill`), and when
-- the account leaves the room.
CREATE TABLE room_sync_markers (
    account_id  UUID        NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    room_id     TEXT        NOT NULL,
    token       TEXT        NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, room_id)
);

CREATE TRIGGER room_sync_markers_set_updated_at
    BEFORE UPDATE ON room_sync_markers
    FOR EACH ROW EXECUTE FUNCTION trigger_set_updated_at();

-- The room's marker from before the hole, sent as the `to` of every page. A row
-- that has one reads until the homeserver has nothing left above it, instead
-- of stopping at stored history. NULL keeps the earlier rule: the room had no
-- marker, or the row gave its marker up (a rejected token, repeated timeouts).
ALTER TABLE room_timeline_gaps ADD COLUMN to_token TEXT;
