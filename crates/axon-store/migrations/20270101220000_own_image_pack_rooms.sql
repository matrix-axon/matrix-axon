-- The room that holds the packs each account made for itself (ADR 0156
-- section 2): the last one Axon created or reused for a "Just me" pack.
--
-- Only a hint about where to look first. The user may have left or shared the
-- room from another client, so the homeserver is asked before it is used again,
-- and a row that no longer fits is replaced by the next pack's room. Without
-- the row, the room is found by its type once it has synced.
CREATE TABLE own_image_pack_rooms (
    account_id  UUID        PRIMARY KEY REFERENCES accounts(account_id) ON DELETE CASCADE,
    room_id     TEXT        NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TRIGGER own_image_pack_rooms_set_updated_at
    BEFORE UPDATE ON own_image_pack_rooms
    FOR EACH ROW EXECUTE FUNCTION trigger_set_updated_at();
