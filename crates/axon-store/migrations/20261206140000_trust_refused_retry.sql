-- NULL means there is no account-wide retry to run. Zero starts at the first
-- event, and positive values are the last processed events.id.
ALTER TABLE accounts ADD COLUMN trust_refused_retry_cursor BIGINT;

-- Persist the retry intent with the policy change, including when a fresh
-- login resets the policy. A repeated write of the same setting leaves the
-- current cursor alone.
CREATE FUNCTION set_trust_refused_retry_cursor() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.trust_refused_retry_cursor := CASE WHEN NEW.exclude_insecure_devices THEN NULL ELSE 0 END;
    RETURN NEW;
END;
$$;

CREATE TRIGGER accounts_trust_refused_retry_cursor
    BEFORE UPDATE OF exclude_insecure_devices ON accounts
    FOR EACH ROW
    WHEN (OLD.exclude_insecure_devices IS DISTINCT FROM NEW.exclude_insecure_devices)
    EXECUTE FUNCTION set_trust_refused_retry_cursor();

CREATE INDEX events_trust_refused_account_idx ON events (account_id, id)
    WHERE content IS NULL AND utd_reason = 'sender_not_trusted';

CREATE INDEX events_trust_refused_sender_idx ON events (account_id, sender, id)
    WHERE content IS NULL AND utd_reason = 'sender_not_trusted';

-- Older builds could disable the policy without scheduling a retry.
UPDATE accounts a SET trust_refused_retry_cursor = 0
WHERE NOT a.exclude_insecure_devices AND EXISTS (
    SELECT 1 FROM events e WHERE e.account_id = a.account_id
        AND e.content IS NULL AND e.utd_reason = 'sender_not_trusted'
);
