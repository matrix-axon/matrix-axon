-- ADR 0147. The selection belongs to the account. Room summaries are
-- rebuildable projections, so a foreign key to them would lose selections.
CREATE TABLE room_bridges (
    account_id UUID NOT NULL REFERENCES accounts (account_id) ON DELETE CASCADE,
    room_id TEXT NOT NULL,
    bridge_user_id TEXT NOT NULL CHECK (octet_length(bridge_user_id) BETWEEN 4 AND 255),
    PRIMARY KEY (account_id, room_id)
);
