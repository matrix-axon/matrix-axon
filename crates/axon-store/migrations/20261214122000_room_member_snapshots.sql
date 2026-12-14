-- ADR 0137. The acquisition row owns the entire snapshot, including
-- deletion on an epoch change, purge, or account removal.
ALTER TABLE room_detail_acquisitions
    DROP CONSTRAINT room_detail_acquisitions_kind_check,
    ADD CHECK (kind IN ('local_aliases', 'directory_visibility', 'absence', 'members')),
    ADD CHECK (kind <> 'members' OR (value IS NULL AND
        value_status IN ('available', 'too_large', 'forbidden')));

CREATE TABLE room_member_snapshots (
    account_id UUID NOT NULL,
    room_id TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'members' CHECK (kind = 'members'),
    state_type TEXT NOT NULL DEFAULT '' CHECK (state_type = ''),
    state_key TEXT NOT NULL,
    event_id TEXT NOT NULL,
    origin_ts BIGINT NOT NULL,
    membership TEXT NOT NULL CHECK (membership IN ('join', 'invite', 'knock', 'ban', 'leave')),
    -- Only needed for authorization of a subsequent redaction.
    sender TEXT,
    redacted BOOLEAN NOT NULL,
    display_name TEXT,
    avatar_url TEXT,
    PRIMARY KEY (account_id, room_id, state_key),
    FOREIGN KEY (account_id, room_id, kind, state_type)
        REFERENCES room_detail_acquisitions ON DELETE CASCADE,
    CHECK ((membership = 'leave') = (sender IS NULL)),
    CHECK ((membership <> 'leave' AND NOT redacted)
           OR (display_name IS NULL AND avatar_url IS NULL))
);

CREATE INDEX room_member_snapshot_redactions
    ON room_member_snapshots (account_id, room_id, event_id)
    WHERE NOT redacted AND sender IS NOT NULL;
CREATE INDEX room_member_snapshot_avatars
    ON room_member_snapshots (account_id, avatar_url)
    WHERE octet_length(avatar_url) <= 2048;
