-- Record the SDK profile fallback disclosed by GET /members, scoped to the
-- same member state event and the account's current join event.
CREATE SEQUENCE member_profile_avatar_lookup_seq;

CREATE TABLE member_profile_avatars (
    account_id UUID NOT NULL,
    room_id TEXT NOT NULL,
    event_type TEXT GENERATED ALWAYS AS ('m.room.member'::text) STORED,
    state_key TEXT NOT NULL,
    member_event_id TEXT NOT NULL,
    join_event_id TEXT NOT NULL,
    lookup_version BIGINT NOT NULL,
    avatar_url TEXT CHECK (octet_length(avatar_url) <= 2048),
    PRIMARY KEY (account_id, room_id, state_key),
    FOREIGN KEY (account_id, room_id, event_type, state_key)
        REFERENCES room_state (account_id, room_id, event_type, state_key) ON DELETE CASCADE
);

CREATE INDEX member_profile_avatars_mxc_idx
    ON member_profile_avatars (account_id, avatar_url)
    WHERE avatar_url IS NOT NULL;
