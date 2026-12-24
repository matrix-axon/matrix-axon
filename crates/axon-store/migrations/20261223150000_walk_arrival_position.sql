-- Where a history walk has reached in arrival order (ADR 0089, #1612), saved
-- with the token it resumes from: the position for the next page's events,
-- before every event the walk has passed.
--
-- Meaningful only while the row has a token. NULL means the walk has not passed
-- a stored event yet, or saved its token before this column existed.
ALTER TABLE room_backfill ADD COLUMN arrival_position BIGINT;
ALTER TABLE room_timeline_gaps ADD COLUMN arrival_position BIGINT;
ALTER TABLE room_history_verify ADD COLUMN arrival_position BIGINT;
