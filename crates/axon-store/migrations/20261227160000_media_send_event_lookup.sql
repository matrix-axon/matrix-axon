-- Look up a synced event by its send transaction without scanning a room.
CREATE INDEX events_media_send_transaction_idx ON events
    (account_id, room_id, (raw_event -> 'unsigned' ->> 'transaction_id'))
    WHERE (raw_event -> 'unsigned' ->> 'transaction_id') LIKE 'axon-media-%';
