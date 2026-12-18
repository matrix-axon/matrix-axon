-- Reconciling asynchronous media sends from sync (ADR 0143 section 2; issue
-- 1464).
--
-- The event ID sync ingest saw for a dispatched attempt that was still
-- `sending`. Its settlement reads it as well as the stored event, so the
-- evidence holds when the event row could not be written. Cleared when the
-- attempt settles or another is accepted.
ALTER TABLE media_sends ADD COLUMN observed_event_id TEXT;

-- `reconciliation_open` now also marks a `failed` attempt whose rejection
-- came after its dispatch marker: if its event shows up after all, the send
-- becomes `sent` and cannot be retried into a second event. Clients still
-- see the flag only on `outcome_unknown`.
UPDATE media_sends SET reconciliation_open = true
    WHERE state = 'failed' AND dispatched_attempt = attempt;

-- The reconciliation sweep runs every few seconds and reads only these rows,
-- while the table keeps every send's terminal record for the account's
-- lifetime.
CREATE INDEX media_sends_open_reconciliation_idx
    ON media_sends (account_id)
    WHERE reconciliation_open;
