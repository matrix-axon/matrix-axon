-- Asynchronous media sends (ADR 0143 sections 1, 2 and 5; issue 1463).
--
-- One row per client transaction `(account_id, room_id, txn_id)`. It records
-- the accepted attempts of one logical send, the identity that must run them,
-- and the dispatch marker that keeps an event from being sent twice. A row
-- outlives its send: the compact terminal record, the fingerprint and the
-- accepted retry selectors stay for the account's lifetime, so a replay is
-- never mistaken for a new send.
CREATE TABLE media_sends (
    send_id             UUID        PRIMARY KEY,
    account_id          UUID        NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    room_id             TEXT        NOT NULL CHECK (room_id <> ''),
    txn_id              TEXT        NOT NULL CHECK (length(txn_id) BETWEEN 1 AND 64),
    -- The Matrix identity and device that accepted the send. A worker runs
    -- an attempt only under this identity (ADR 0143 section 2).
    matrix_user_id      TEXT        NOT NULL CHECK (matrix_user_id <> ''),
    homeserver_url      TEXT        NOT NULL CHECK (homeserver_url <> ''),
    device_id           TEXT        NOT NULL CHECK (device_id <> ''),
    -- SHA-256 of the canonical request, without upload ids or `retry_of`.
    fingerprint         BYTEA       NOT NULL CHECK (length(fingerprint) = 32),
    -- The latest accepted attempt, from 1. Zero while the initial request is
    -- still being admitted, when the row is not yet visible to clients.
    attempt             INTEGER     NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    -- Increases with every change a client can see.
    revision            BIGINT      NOT NULL DEFAULT 0 CHECK (revision >= 0),
    state               TEXT        NOT NULL CHECK (state IN (
                            'admitting', 'queued', 'uploading', 'sending',
                            'sent', 'failed', 'outcome_unknown')),
    -- An admission in progress for attempt `provisional_attempt`, and the
    -- `retry_of` it was requested with (0 for the initial request). Its
    -- uploads are claimed under it. Boot releases any that a restart left.
    provisional_attempt INTEGER     CHECK (provisional_attempt >= 1),
    provisional_selector INTEGER    CHECK (provisional_selector >= 0),
    -- Every accepted `retry_of`, with 0 for the initial request.
    accepted_selectors  INTEGER[]   NOT NULL DEFAULT '{}',
    -- The validated request an attempt runs: message fields, relation,
    -- `info`, previews and the upload ids it claimed. Cleared on settlement.
    request             JSONB,
    -- The client thumbnail as preflight normalised it (ADR 0142 section 2),
    -- so a restarted worker sends what was validated. Cleared on settlement.
    thumbnail           BYTEA,
    thumbnail_mimetype  TEXT,
    thumbnail_width     INTEGER     CHECK (thumbnail_width > 0),
    thumbnail_height    INTEGER     CHECK (thumbnail_height > 0),
    -- When a queued attempt that no worker has started fails (section 5).
    queue_deadline      TIMESTAMPTZ,
    -- The dispatch marker: the attempt whose room-event request may have
    -- reached the homeserver. Committed before the request is transmitted;
    -- an attempt with a marker is never dispatched again.
    dispatched_attempt  INTEGER     CHECK (dispatched_attempt >= 1),
    event_id            TEXT,
    error_code          TEXT,
    retry_allowed       BOOLEAN     NOT NULL DEFAULT false,
    -- `outcome_unknown` only: whether the originating session can still
    -- supply evidence of the event (issue 1464 closes it).
    reconciliation_open BOOLEAN     NOT NULL DEFAULT false,
    settled_at          TIMESTAMPTZ,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (account_id, room_id, txn_id),
    CHECK ((provisional_attempt IS NULL) = (provisional_selector IS NULL)),
    CHECK ((state = 'admitting') = (attempt = 0)),
    CHECK (state <> 'sent' OR event_id IS NOT NULL),
    CHECK (state <> 'failed' OR error_code IS NOT NULL),
    CHECK (state <> 'queued' OR queue_deadline IS NOT NULL),
    CHECK (dispatched_attempt IS NULL OR dispatched_attempt <= attempt),
    CHECK ((thumbnail IS NULL) = (thumbnail_mimetype IS NULL)
       AND (thumbnail IS NULL) = (thumbnail_width IS NULL)
       AND (thumbnail IS NULL) = (thumbnail_height IS NULL))
);

CREATE TRIGGER media_sends_set_updated_at
    BEFORE UPDATE ON media_sends
    FOR EACH ROW EXECUTE FUNCTION trigger_set_updated_at();

-- The worker's queue and the boot recovery scan only active rows.
CREATE INDEX media_sends_active_idx
    ON media_sends (state, updated_at)
    WHERE state IN ('admitting', 'queued', 'uploading', 'sending')
       OR provisional_attempt IS NOT NULL;

-- A staged upload claimed by an asynchronous send belongs to that send's
-- attempt: the legacy boot reset of `sending` rows, the expiry sweeper and
-- explicit deletion leave it alone until the send settles it.
ALTER TABLE media_uploads
    -- No delete action: a send releases or consumes its uploads before its
    -- row can go, and deleting an account cascades to both tables.
    ADD COLUMN send_id      UUID REFERENCES media_sends(send_id),
    ADD COLUMN send_attempt INTEGER,
    ADD CONSTRAINT media_uploads_send_owner_check
        CHECK ((send_id IS NULL) = (send_attempt IS NULL)
           AND (send_id IS NULL OR state = 'sending'));

CREATE INDEX media_uploads_send_idx
    ON media_uploads (send_id, send_attempt)
    WHERE send_id IS NOT NULL;
