-- When the homeserver ended an account's session (ADR 0154).
--
-- Set together with `state = 'deactivated'` when Axon signs an account out
-- because its homeserver no longer accepts the session. NULL for an account
-- the user logged out, and for every `active` account: both paths that make an
-- account `active` clear it.
ALTER TABLE accounts
    ADD COLUMN session_rejected_at TIMESTAMPTZ;
