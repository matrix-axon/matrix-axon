-- A receipt is reserved before a tracked text or sticker send can dispatch.
-- Keep it for the account's lifetime so a lost response or restart cannot
-- turn the same client transaction into a new send.
CREATE TABLE message_send_receipts (
    receipt_id UUID PRIMARY KEY,
    account_id UUID NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    txn_id UUID NOT NULL,
    fingerprint BYTEA NOT NULL CHECK (length(fingerprint) = 32),
    event_id TEXT,
    UNIQUE (account_id, room_id, txn_id)
);
