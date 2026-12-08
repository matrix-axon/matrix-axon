-- A successful send can return its event ID before the normal sync upsert.
CREATE TABLE outgoing_room_key_withheld (
    account_id UUID NOT NULL REFERENCES accounts (account_id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    device_count BIGINT NOT NULL CHECK (device_count > 0),
    user_count BIGINT NOT NULL CHECK (user_count > 0 AND user_count <= device_count),
    PRIMARY KEY (account_id, event_id)
);

CREATE INDEX outgoing_room_key_withheld_room_idx
    ON outgoing_room_key_withheld (account_id, room_id);

CREATE FUNCTION delete_outgoing_room_key_withheld() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM outgoing_room_key_withheld w
    USING deleted_events e
    WHERE w.account_id = e.account_id AND w.event_id = e.event_id;
    RETURN NULL;
END;
$$;

CREATE TRIGGER outgoing_room_key_withheld_delete AFTER DELETE ON events
REFERENCING OLD TABLE AS deleted_events
FOR EACH STATEMENT EXECUTE FUNCTION delete_outgoing_room_key_withheld();
