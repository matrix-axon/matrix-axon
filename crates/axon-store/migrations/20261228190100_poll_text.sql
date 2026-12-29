-- Text for stored polls (ADR 0155 section 3).
--
-- Poll starts have no `content.body`, so rows stored before this have no text
-- and are missing from search and room previews. Poll ends sometimes do have
-- one, and anyone can send an end saying anything, so theirs is removed, as is
-- any on a vote.
--
-- The functions follow `axon_core::poll::start_text`, which fills new rows. They
-- exist only while this migration runs. `poll_text_migration_matches_ingestion`
-- in `tests/polls.rs` compares the two.

CREATE FUNCTION poll_text_migration_plain(v JSONB) RETURNS TEXT
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN jsonb_typeof(v->'org.matrix.msc1767.text') = 'string'
            THEN v->>'org.matrix.msc1767.text'
        WHEN jsonb_typeof(v->'m.text') = 'array' THEN (
            SELECT part.value->>'body'
            FROM jsonb_array_elements(v->'m.text') WITH ORDINALITY AS part(value, ord)
            WHERE jsonb_typeof(part.value->'body') = 'string'
              AND (NOT part.value ? 'mimetype' OR part.value->>'mimetype' = 'text/plain')
            ORDER BY part.ord LIMIT 1)
    END
$$;

-- The text of a well-formed poll, or NULL.
CREATE FUNCTION poll_text_migration_poll(content JSONB) RETURNS TEXT
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
    block JSONB := COALESCE(content->'org.matrix.msc3381.poll.start', content->'m.poll');
    question TEXT := poll_text_migration_plain(block->'question');
    own TEXT := poll_text_migration_plain(content);
    answers TEXT;
BEGIN
    IF question IS NULL OR question !~ '[^[:space:]]'
       OR jsonb_typeof(block->'answers') IS DISTINCT FROM 'array' THEN
        RETURN NULL;
    END IF;
    SELECT string_agg(kept.n || '. ' || kept.label, E'\n' ORDER BY kept.n) INTO answers
    FROM (
        SELECT row_number() OVER (ORDER BY ord) AS n, label
        FROM (
            SELECT DISTINCT ON (id) id, ord, label
            FROM (
                SELECT CASE WHEN jsonb_typeof(COALESCE(answer.value->'id', answer.value->'m.id'))
                                 = 'string'
                            THEN COALESCE(answer.value->'id', answer.value->'m.id')#>>'{}' END AS id,
                       answer.ord,
                       poll_text_migration_plain(answer.value) AS label
                FROM jsonb_array_elements(block->'answers')
                     WITH ORDINALITY AS answer(value, ord)
            ) parsed
            WHERE id <> '' AND label IS NOT NULL
            ORDER BY id, ord
        ) distinct_answers
        ORDER BY ord LIMIT 20
    ) kept;
    IF answers IS NULL THEN
        RETURN NULL;
    END IF;
    RETURN CASE WHEN own ~ '[^[:space:]]' THEN own ELSE question || E'\n' || answers END;
END;
$$;

CREATE TEMP TABLE poll_text_changed ON COMMIT DROP AS
WITH wanted AS (
    SELECT e.id, CASE
        WHEN e.event_type NOT IN ('org.matrix.msc3381.poll.start', 'm.poll.start') THEN NULL
        WHEN e.content->'m.relates_to'->>'rel_type' = 'm.replace'
            THEN poll_text_migration_poll(e.content->'m.new_content')
        ELSE COALESCE(
            poll_text_migration_poll(e.content),
            substring(poll_text_migration_plain(e.content) FROM '^.*[^[:space:]].*$'))
    END AS text
    FROM events e
    WHERE e.event_type IN (
            'org.matrix.msc3381.poll.start', 'm.poll.start',
            'org.matrix.msc3381.poll.response', 'm.poll.response',
            'org.matrix.msc3381.poll.end', 'm.poll.end')
      AND e.content IS NOT NULL
), written AS (
    UPDATE events e SET decrypted_body_text = wanted.text
    FROM wanted
    WHERE e.id = wanted.id AND e.decrypted_body_text IS DISTINCT FROM wanted.text
    RETURNING e.account_id, e.room_id, e.event_id
)
SELECT * FROM written;

INSERT INTO search_outbox (account_id, event_id)
SELECT account_id, event_id FROM poll_text_changed;

-- A room's activity follows its newest event with text, so it can move in either
-- direction, or stay on an event that now has text or no longer does. Same rule as `Store::rebuild_room_summaries`, but in place: the
-- other columns of the row are not derived from `events`.
UPDATE room_summaries s
SET last_activity_ts = newest.origin_ts,
    last_event_id = newest.event_id,
    last_event_row_id = newest.id,
    last_activity_is_content = newest.is_content
FROM (SELECT DISTINCT account_id, room_id FROM poll_text_changed) changed
CROSS JOIN LATERAL (
    SELECT * FROM (
        (SELECT e.origin_ts, e.event_id, e.id, TRUE AS is_content
         FROM events e
         WHERE e.account_id = changed.account_id AND e.room_id = changed.room_id
           AND e.decrypted_body_text IS NOT NULL
         ORDER BY e.origin_ts DESC, e.id DESC LIMIT 1)
        UNION ALL
        (SELECT e.origin_ts, e.event_id, e.id, FALSE
         FROM events e
         WHERE e.account_id = changed.account_id AND e.room_id = changed.room_id
         ORDER BY e.origin_ts DESC, e.id DESC LIMIT 1)
    ) candidates
    ORDER BY is_content DESC LIMIT 1
) newest
WHERE s.account_id = changed.account_id AND s.room_id = changed.room_id
  AND (s.last_event_row_id, s.last_activity_is_content)
      IS DISTINCT FROM (newest.id, newest.is_content);

DROP FUNCTION poll_text_migration_poll(JSONB);
DROP FUNCTION poll_text_migration_plain(JSONB);
