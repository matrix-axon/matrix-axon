-- Add migration script here
-- Index current room and member avatars by account and MXC.
-- Keep keys within the media-reference size limit and PostgreSQL's B-tree tuple limit.
CREATE INDEX room_state_room_avatar_mxc_idx
    ON room_state (account_id, (content->>'url'))
    WHERE event_type = 'm.room.avatar' AND state_key = ''
      AND redacted IS DISTINCT FROM true
      AND octet_length(content->>'url') <= 2048;

CREATE INDEX room_state_member_avatar_mxc_idx
    ON room_state (account_id, (content->>'avatar_url'))
    WHERE event_type = 'm.room.member'
      AND redacted IS DISTINCT FROM true
      AND octet_length(content->>'avatar_url') <= 2048;
