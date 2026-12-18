-- ADR 0147. A selection owns its pending work, including through a restart.
-- NULL retry_at means idle. A pass scans past failures so later pages can
-- recover, then resumes from the earliest gap or a new trust notification.
ALTER TABLE room_bridges
    ADD COLUMN retry_id UUID NOT NULL DEFAULT gen_random_uuid(),
    ADD COLUMN retry_at TIMESTAMPTZ DEFAULT now(),
    ADD COLUMN retry_cursor BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN retry_through BIGINT,
    ADD COLUMN retry_from BIGINT;

-- Repeating the same PUT must preserve both progress and idle state.
CREATE FUNCTION reset_bridge_retry() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.retry_id := gen_random_uuid();
    NEW.retry_at := now();
    NEW.retry_cursor := 0;
    NEW.retry_through := NULL;
    NEW.retry_from := NULL;
    RETURN NEW;
END;
$$;

CREATE TRIGGER room_bridges_reset_retry
    BEFORE UPDATE OF bridge_user_id ON room_bridges
    FOR EACH ROW
    WHEN (OLD.bridge_user_id IS DISTINCT FROM NEW.bridge_user_id)
    EXECUTE FUNCTION reset_bridge_retry();

CREATE INDEX events_bridge_retry_idx ON events (account_id, room_id, id)
    WHERE content IS NULL AND utd_reason = 'sender_not_trusted'
      AND utd_reason_detail = 'mismatched_sender';
