-- Each joined room's notification mode, as the room list shows it (ADR 0145
-- § 1, read through `GET /v1/rooms`).
--
-- The homeserver's `m.push_rules` stays the only source of truth. The sync
-- engine evaluates it with matrix-sdk and caches the answer here, so the list
-- needs no push-rule evaluation per read and a room-list delta (ADR 0134) can
-- tell which rooms changed. A room with no row has not been captured yet.
--
-- `mode` is the room's own setting, or 'default'. `effective_mode` is the mode
-- in force; it is NULL for a room on 'default' while Axon does not know
-- whether the room is encrypted and the account's defaults differ on that.
CREATE TABLE room_notification_modes (
    account_id     UUID        NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    room_id        TEXT        NOT NULL,
    mode           TEXT        NOT NULL
        CHECK (mode IN ('default', 'all', 'mentions_and_keywords', 'mute')),
    effective_mode TEXT
        CHECK (effective_mode IN ('all', 'mentions_and_keywords', 'mute')),
    -- The statement clock, like `room_summaries.list_changed_at`: a delta
    -- compares this with its cursor.
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (account_id, room_id)
);

CREATE TRIGGER room_notification_modes_set_updated_at
    BEFORE UPDATE ON room_notification_modes
    FOR EACH ROW EXECUTE FUNCTION trigger_set_updated_at();

-- A deleted row leaves nothing to carry a time, and the list then shows the
-- room with no mode, so the delete stamps the room's summary instead. The
-- function is the one migration 20261110120000 wrote for unread-count deletes;
-- it reads only `account_id` and `room_id` from the deleted rows.
CREATE TRIGGER room_notification_modes_stamp_list_change
    AFTER DELETE ON room_notification_modes
    REFERENCING OLD TABLE AS gone
    FOR EACH STATEMENT
    EXECUTE FUNCTION stamp_room_list_unread_delete();
