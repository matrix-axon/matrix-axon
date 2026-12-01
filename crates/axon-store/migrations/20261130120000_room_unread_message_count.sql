-- Unread messages, whether or not they notify (issue #1310, amends ADR 0070).
--
-- `unread_message_count` caches matrix-sdk's client-side, receipt-derived
-- `Room::num_unread_messages()`: messages from others after the user's read
-- receipt, counted whatever the push rules say. A muted room keeps
-- `notification_count` at 0, so without this a client cannot tell a muted room
-- with new messages from one with none.
--
-- The column lives on `room_unread_counts`, so a change to it alone bumps that
-- row's `updated_at`, which room-list deltas already read (ADR 0134). Existing
-- rows read 0 until the sync engine's next capture of the room.
ALTER TABLE room_unread_counts
    ADD COLUMN unread_message_count BIGINT NOT NULL DEFAULT 0;
