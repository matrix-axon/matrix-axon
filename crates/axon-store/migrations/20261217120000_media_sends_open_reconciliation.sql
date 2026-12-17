-- Asynchronous media sends whose outcome is unknown and whose originating
-- session can still prove it (ADR 0143 section 2; issue 1464). The
-- reconciliation sweep runs every few seconds and reads only these rows,
-- while the table keeps every send's terminal record for the account's
-- lifetime.
CREATE INDEX media_sends_open_reconciliation_idx
    ON media_sends (account_id)
    WHERE state = 'outcome_unknown' AND reconciliation_open;
