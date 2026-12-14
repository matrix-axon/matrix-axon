-- ADR 0147. A linked read can precede ingestion, and a purged room's
-- sessions may still be usable. Only account deletion retires the bindings.
CREATE TABLE megolm_replay (
    account_id UUID NOT NULL REFERENCES accounts (account_id) ON DELETE CASCADE,
    session_hash BYTEA NOT NULL CHECK (octet_length(session_hash) = 32),
    message_index BIGINT NOT NULL CHECK (message_index BETWEEN 0 AND 4294967295),
    event_hash BYTEA NOT NULL CHECK (octet_length(event_hash) = 32),
    binding BYTEA NOT NULL CHECK (octet_length(binding) = 32),
    PRIMARY KEY (account_id, session_hash, message_index),
    UNIQUE (account_id, event_hash)
);
