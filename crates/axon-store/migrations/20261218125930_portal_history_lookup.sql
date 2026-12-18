-- Find initial bridge announcements in events without scanning the timeline.
-- Room creation normally comes from room_state. This index covers the fallback
-- when the creation event is only present in events.
CREATE INDEX events_portal_history_idx ON events (account_id, room_id, event_type, origin_ts)
    WHERE event_type IN ('m.room.create', 'm.bridge', 'uk.half-shot.bridge')
      AND raw_event->>'state_key' IS NOT NULL;
