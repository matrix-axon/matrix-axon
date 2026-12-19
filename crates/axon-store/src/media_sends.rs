//! Durable records of asynchronous media sends (ADR 0143 sections 1, 2 and 5;
//! issue 1463).
//!
//! One row per client transaction `(account_id, room_id, txn_id)`. The row
//! moves through these states, each change a client can see increasing its
//! `revision`:
//!
//! ```text
//! admitting ─accept─▶ queued ─start─▶ uploading ─uploaded─▶ sending ─settle─▶ sent
//!     │                 │                 │                    │             failed
//!     └─abandon─▶ gone  └─expire─▶ failed  └──── settle ───────┴──────────▶ outcome_unknown
//! ```
//!
//! A `failed` send that allows a retry can be admitted again under a new
//! attempt number. While that admission runs the row keeps its `failed` state
//! and carries the `provisional_attempt`; accepting it moves the row back to
//! `queued`.
//!
//! The uploads an attempt claimed carry its `send_id` and `send_attempt` and
//! stay `sending` until the send settles: the legacy boot reset, the expiry
//! sweeper and explicit deletion leave them alone. Settling the job and its
//! uploads happens in one transaction. The store returns the upload rows it
//! consumed or released, and the staging service removes the files.
//!
//! The dispatch marker (`dispatched_attempt`) is committed immediately before
//! the room-event request can reach the homeserver. An attempt with a marker
//! is never dispatched again: a restart turns it into `outcome_unknown`.
//!
//! Reconciliation (ADR 0143 section 2, issue 1464) settles a dispatched
//! attempt `sent` on positive evidence: an event in the send's room, from its
//! Matrix identity, whose `unsigned.transaction_id` names the attempt. The
//! homeserver includes that field only for the device that sent the event.
//! The evidence wins over an unknown outcome and over a rejection reported
//! after the dispatch marker: the event is in the room, and a retry would
//! post it again. `reconciliation_open` marks the sends it can still settle:
//! `outcome_unknown`, and `failed` after the marker.
//!
//! The evidence is the stored event row, or the event ID sync ingest saw
//! while the attempt was still `sending` (`observed_event_id`, kept for when
//! the event row could not be written). So:
//!
//! - settling a dispatched attempt looks for its event first, and settles it
//!   `sent` if it was seen, whatever outcome the worker reports;
//! - sync ingest records what it sees ([`Store::reconcile_media_send`]): it
//!   settles an open send, or notes the event on a `sending` one;
//! - a sweep ([`Store::reconcile_media_sends_from_events`]) settles any open
//!   send whose event was stored but whose reconciliation was not recorded;
//! - admitting a retry of an open `failed` send looks for its event first.
//!
//! A missing transaction ID, or an event never seen, leaves the outcome as
//! it was.
//!
//! Logout ends the evidence: only the device that sent an event learns its
//! transaction ID. Once the account is no longer `active` on the device the
//! attempt runs under, admission cannot accept the attempt and no dispatch
//! marker can be written, so no new event request starts
//! ([`session_current`] holds the account row against the logout's state
//! change, and a later login's new device fails the check too). Logout then fails the queued attempts
//! ([`Store::fail_queued_media_sends_at_logout`]) and, after its sync stops,
//! closes reconciliation for good ([`Store::close_media_send_reconciliation`]).
//! Boot does both for any account a logout left part way.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx_core::row::Row;
use sqlx_postgres::{PgConnection, PgRow, Postgres};
use uuid::Uuid;

use axon_core::media_attempt::failure_codes::{ACCOUNT_UNAVAILABLE, QUEUE_TIMEOUT};
use axon_core::media_attempt::{MediaSendPhase, MediaSendStatus, MATRIX_TRANSACTION_PREFIX};

use crate::media_uploads::MEDIA_UPLOAD_COLUMNS;
use crate::{MediaUpload, Store, StoreError};

/// Where an asynchronous media send is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSendState {
    /// The initial request is being admitted. Not visible to clients.
    Admitting,
    Queued,
    Uploading,
    Sending,
    Sent,
    Failed,
    OutcomeUnknown,
}

impl MediaSendState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitting => "admitting",
            Self::Queued => "queued",
            Self::Uploading => "uploading",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    /// Whether the send has finished, one way or another.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Sent | Self::Failed | Self::OutcomeUnknown)
    }

    fn from_db(s: &str) -> Result<Self, sqlx_core::Error> {
        Ok(match s {
            "admitting" => Self::Admitting,
            "queued" => Self::Queued,
            "uploading" => Self::Uploading,
            "sending" => Self::Sending,
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            "outcome_unknown" => Self::OutcomeUnknown,
            other => {
                return Err(sqlx_core::Error::ColumnDecode {
                    index: "state".to_owned(),
                    source: format!("unknown media send state {other:?}").into(),
                })
            }
        })
    }
}

/// The Matrix identity and device an attempt was accepted under, and that
/// must run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSendIdentity {
    pub matrix_user_id: String,
    pub homeserver_url: String,
    pub device_id: String,
}

/// A client thumbnail as preflight normalised it (ADR 0142 section 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSendThumbnail {
    pub bytes: Vec<u8>,
    pub mimetype: String,
    pub width: u32,
    pub height: u32,
}

/// A send's record, without the request it runs.
#[derive(Debug, Clone)]
pub struct MediaSendRecord {
    pub send_id: Uuid,
    pub account_id: Uuid,
    pub room_id: String,
    pub txn_id: String,
    pub identity: MediaSendIdentity,
    pub fingerprint: Vec<u8>,
    /// The latest accepted attempt, from 1.
    pub attempt: i32,
    pub revision: i64,
    pub state: MediaSendState,
    /// An admission in progress: its attempt and its `retry_of` (0 for the
    /// initial request).
    pub provisional: Option<(i32, i32)>,
    /// Every accepted `retry_of`, with 0 for the initial request.
    pub accepted_selectors: Vec<i32>,
    pub queue_deadline: Option<DateTime<Utc>>,
    pub dispatched_attempt: Option<i32>,
    pub event_id: Option<String>,
    pub error_code: Option<String>,
    pub retry_allowed: bool,
    pub reconciliation_open: bool,
    pub settled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl sqlx_core::from_row::FromRow<'_, PgRow> for MediaSendRecord {
    fn from_row(row: &PgRow) -> Result<Self, sqlx_core::Error> {
        let state: String = row.try_get("state")?;
        let provisional_attempt: Option<i32> = row.try_get("provisional_attempt")?;
        let provisional_selector: Option<i32> = row.try_get("provisional_selector")?;
        Ok(Self {
            send_id: row.try_get("send_id")?,
            account_id: row.try_get("account_id")?,
            room_id: row.try_get("room_id")?,
            txn_id: row.try_get("txn_id")?,
            identity: MediaSendIdentity {
                matrix_user_id: row.try_get("matrix_user_id")?,
                homeserver_url: row.try_get("homeserver_url")?,
                device_id: row.try_get("device_id")?,
            },
            fingerprint: row.try_get("fingerprint")?,
            attempt: row.try_get("attempt")?,
            revision: row.try_get("revision")?,
            state: MediaSendState::from_db(&state)?,
            provisional: provisional_attempt.zip(provisional_selector),
            accepted_selectors: row.try_get("accepted_selectors")?,
            queue_deadline: row.try_get("queue_deadline")?,
            dispatched_attempt: row.try_get("dispatched_attempt")?,
            event_id: row.try_get("event_id")?,
            error_code: row.try_get("error_code")?,
            retry_allowed: row.try_get("retry_allowed")?,
            reconciliation_open: row.try_get("reconciliation_open")?,
            settled_at: row.try_get("settled_at")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

impl MediaSendRecord {
    /// What a client sees of the send. `None` while its initial request is
    /// still being admitted, when it is not visible.
    pub fn status(&self) -> Option<MediaSendStatus> {
        let state = match self.state {
            MediaSendState::Admitting => return None,
            MediaSendState::Queued => MediaSendPhase::Queued,
            MediaSendState::Uploading => MediaSendPhase::Uploading,
            MediaSendState::Sending => MediaSendPhase::Sending,
            MediaSendState::Sent => MediaSendPhase::Sent,
            MediaSendState::Failed => MediaSendPhase::Failed,
            MediaSendState::OutcomeUnknown => MediaSendPhase::OutcomeUnknown,
        };
        Some(MediaSendStatus {
            account_id: self.account_id,
            room_id: self.room_id.clone(),
            send_id: self.send_id,
            txn_id: self.txn_id.clone(),
            attempt: self.attempt,
            revision: self.revision,
            state,
            event_id: self.event_id.clone(),
            error_code: self.error_code.clone(),
            retry_allowed: self.retry_allowed,
            reconciliation_open: self.reconciliation_open,
        })
    }
}

const RECORD_COLUMNS: &str = "send_id, account_id, room_id, txn_id, matrix_user_id, \
    homeserver_url, device_id, fingerprint, attempt, revision, state, provisional_attempt, \
    provisional_selector, accepted_selectors, queue_deadline, dispatched_attempt, event_id, \
    error_code, retry_allowed, reconciliation_open, settled_at, created_at, updated_at";

/// Everything a worker needs to run one attempt.
#[derive(Debug, Clone)]
pub struct MediaSendJob {
    pub record: MediaSendRecord,
    /// The validated request, as the admission stored it.
    pub request: serde_json::Value,
    pub thumbnail: Option<MediaSendThumbnail>,
    /// The uploads this attempt claimed.
    pub uploads: Vec<MediaUpload>,
}

/// One request to admit a send, or to look one up.
#[derive(Debug, Clone, Copy)]
pub struct MediaSendAdmissionRequest<'a> {
    pub account_id: Uuid,
    pub room_id: &'a str,
    pub txn_id: &'a str,
    pub identity: &'a MediaSendIdentity,
    pub fingerprint: &'a [u8; 32],
    /// The failed attempt this request retries; `None` for the initial
    /// request.
    pub retry_of: Option<i32>,
    /// Every upload the request names. All are claimed, or none.
    pub upload_ids: &'a [Uuid],
}

/// Why a request cannot be admitted under its transaction (ADR 0143 section
/// 2). Each is a `409`, and the request's uploads stay as they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSendConflict {
    /// The transaction was used for a different send.
    Fingerprint,
    /// `retry_of` names an attempt, but no attempt was ever accepted.
    NoAcceptedAttempt,
    /// `retry_of` is not the current failed attempt.
    StaleRetry,
}

/// What [`Store::begin_media_send_admission`] found.
#[derive(Debug, Clone)]
pub enum MediaSendAdmission {
    /// A provisional attempt is reserved and every upload is claimed under
    /// it, in the order the request named them. The caller validates them
    /// and then [accepts](Store::accept_media_send) or
    /// [abandons](Store::abandon_media_send_admission) the attempt.
    Reserved {
        send_id: Uuid,
        attempt: i32,
        uploads: Vec<MediaUpload>,
    },
    /// Answer with this send's current status: the selector was accepted
    /// already, or the send cannot take another attempt.
    Existing(Box<MediaSendRecord>),
    /// The retry's attempt was rejected after its dispatch marker, but its
    /// event is stored: the send is now `sent` and takes no retry (ADR 0143
    /// section 2). Answer with its status, and tell its other clients.
    Reconciled(Box<MediaSendRecord>),
    /// An admission for the same selector is running.
    InProgress {
        send_id: Uuid,
    },
    Conflict(MediaSendConflict),
    /// This upload is missing, expired, or claimed by something else.
    UploadUnavailable(Uuid),
    /// The request names this upload more than once. Nothing was looked up
    /// or claimed: ADR 0143 section 1 requires distinct ids.
    DuplicateUpload(Uuid),
    /// Other admissions of the same transaction kept inserting and abandoning
    /// it while this one waited. Nothing was claimed; try again shortly.
    Contended,
}

/// How many times one admission inserts its transaction's row after finding
/// it gone. Each retry needs another admission to have inserted the row and
/// abandoned it in between, so more than one is already rare.
const ADMISSION_TRIES: u32 = 8;

/// What [`Store::accept_media_send`] commits.
#[derive(Debug, Clone, Copy)]
pub struct MediaSendAcceptance<'a> {
    pub send_id: Uuid,
    pub attempt: i32,
    pub identity: &'a MediaSendIdentity,
    pub request: &'a serde_json::Value,
    pub thumbnail: Option<&'a MediaSendThumbnail>,
    /// How long the attempt may wait for a worker.
    pub queue_window: Duration,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSendSettlement<'a> {
    Sent {
        event_id: &'a str,
    },
    /// A failure known to precede the event request, or an explicit
    /// rejection of it.
    Failed {
        error_code: &'a str,
        retry_allowed: bool,
    },
    /// The event may have been stored. Never dispatched again.
    OutcomeUnknown,
}

/// A settled send and what happened to its uploads.
#[derive(Debug, Clone)]
pub struct SettledMediaSend {
    pub record: MediaSendRecord,
    /// Rows deleted: the staging service removes their files.
    pub consumed: Vec<MediaUpload>,
    /// Rows back to `staged` for a retry, expiring within the retention.
    pub released: Vec<MediaUpload>,
}

/// What [`Store::recover_media_sends`] did at boot.
#[derive(Debug, Clone, Default)]
pub struct MediaSendRecovery {
    /// Abandoned admissions released.
    pub abandoned: u64,
    /// Attempts interrupted before dispatch, queued again.
    pub requeued: Vec<MediaSendRecord>,
    /// Attempts interrupted after their dispatch marker: `sent` if their
    /// event is stored, `outcome_unknown` otherwise.
    pub dispatched: Vec<SettledMediaSend>,
    /// Open sends (`outcome_unknown`, or `failed` after the marker) whose
    /// event is stored, now `sent`.
    pub reconciled: Vec<MediaSendRecord>,
    /// What a logout left part way, for every account that is not `active`:
    /// its queued attempts failed and its reconciliation closed.
    pub logged_out: MediaSendLogout,
}

/// Whether [`Store::mark_media_send_dispatched`] wrote the dispatch marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSendMarker {
    /// Written: the room-event request may be transmitted.
    Written,
    /// Not written, because the account is no longer `active` on the
    /// device that accepted the attempt (or is gone): a logout began, and
    /// perhaps a login on another device followed.
    SessionEnded,
    /// Not written, because the attempt is not `sending` or has its marker.
    NotSending,
}

/// What settling an account's sends at logout did (ADR 0143 section 2).
#[derive(Debug, Clone, Default)]
pub struct MediaSendLogout {
    /// Attempts that had not reached their dispatch marker (queued, or at
    /// logout also `uploading` or `sending`), failed as `account_unavailable`
    /// with their uploads released for a retry after the next login.
    pub failed: Vec<SettledMediaSend>,
    /// Attempts still `sending` after their dispatch marker, which no worker
    /// settled: now `outcome_unknown` (or `sent`, if their event was seen),
    /// their uploads consumed.
    pub interrupted: Vec<SettledMediaSend>,
    /// Open sends whose event the store held, now `sent`.
    pub reconciled: Vec<MediaSendRecord>,
    /// Open sends whose reconciliation is now closed for good.
    pub closed: Vec<MediaSendRecord>,
}

/// An event sync ingest saw that may prove a send reached its room: sent by
/// `sender` and carrying the Matrix transaction ID of `send_id`'s `attempt`
/// (ADR 0143 section 2). The homeserver includes that ID only for the device
/// that sent the event, so no device is named here: closing reconciliation
/// at logout is what stops a later session from settling the send.
#[derive(Debug, Clone, Copy)]
pub struct MediaSendEvidence<'a> {
    pub account_id: Uuid,
    pub room_id: &'a str,
    pub sender: &'a str,
    pub send_id: Uuid,
    pub attempt: i32,
    pub event_id: &'a str,
}

/// What [`Store::reconcile_media_send`] did.
#[derive(Debug, Clone)]
pub enum MediaSendReconciliation {
    /// The send was `outcome_unknown` or `failed` with reconciliation open,
    /// and is now `sent` with the event's ID. A retry being admitted was
    /// called off and its uploads released.
    Reconciled(Box<MediaSendRecord>),
    /// The attempt is still `sending`. The event's ID is recorded, and its
    /// settlement will be `sent` whatever the worker reports.
    Observed(Box<MediaSendRecord>),
    /// Nothing changed. The send the evidence names, as it stands, if the
    /// account has it in that room: already settled, closed, or under
    /// another identity or attempt.
    Unchanged(Option<Box<MediaSendRecord>>),
}

/// How far a stored event's `origin_server_ts` may fall outside the send's
/// lifetime and still prove it: the timestamp is the homeserver's clock, not
/// ours. The bound keeps the lookup to one stretch of one room's timeline.
const EVIDENCE_CLOCK_SKEW_MS: i64 = 60 * 60 * 1000;

/// A subquery for the ID of the stored event that proves the dispatched
/// attempt of the send aliased `s` reached its room, or NULL. `prefix` and
/// `skew` are the placeholders bound to [`MATRIX_TRANSACTION_PREFIX`] and
/// [`EVIDENCE_CLOCK_SKEW_MS`]; `until` is the SQL time the event cannot
/// postdate, before the skew.
fn evidence_sql(prefix: &str, skew: &str, until: &str) -> String {
    format!(
        "(SELECT e.event_id FROM events e \
          WHERE e.account_id = s.account_id AND e.room_id = s.room_id \
            AND e.sender = s.matrix_user_id \
            AND e.origin_ts BETWEEN \
                (extract(epoch FROM s.created_at) * 1000)::bigint - {skew} \
                AND (extract(epoch FROM {until}) * 1000)::bigint + {skew} \
            AND e.raw_event -> 'unsigned' ->> 'transaction_id' \
                = {prefix} || s.send_id::text || '-' || s.dispatched_attempt::text \
          ORDER BY e.id LIMIT 1)"
    )
}

/// A queued attempt, as the worker's scheduler sees it.
#[derive(Debug, Clone)]
pub struct QueuedMediaSend {
    pub send_id: Uuid,
    pub account_id: Uuid,
    pub attempt: i32,
    pub queue_deadline: DateTime<Utc>,
}

/// States in which an attempt is still active.
const ACTIVE: &[&str] = &["queued", "uploading", "sending"];

impl Store {
    /// Reserve an attempt for a request under its transaction, or find what
    /// the transaction already holds (ADR 0143 section 2). Serialised by the
    /// transaction's row lock: the transaction is looked up, and the request
    /// checked against it, before any upload row is touched.
    ///
    /// - A new transaction is reserved for its initial request. `retry_of`
    ///   on a new transaction is a conflict.
    /// - A different fingerprint is a conflict.
    /// - A selector already accepted, or any request without `retry_of`
    ///   after acceptance, gets the current status.
    /// - A retry of the current attempt of a `failed` send that allows one
    ///   reserves the next attempt. Any other retry of such a send is a
    ///   conflict, and a retry of any other send gets the current status.
    ///
    /// Reserving claims every upload in the same transaction: all of them,
    /// or none and [`MediaSendAdmission::UploadUnavailable`]. A request that
    /// names an upload twice is [`MediaSendAdmission::DuplicateUpload`],
    /// before anything is looked up.
    pub async fn begin_media_send_admission(
        &self,
        request: &MediaSendAdmissionRequest<'_>,
    ) -> Result<MediaSendAdmission, StoreError> {
        // `reserve` pairs each requested id with one claimed row, so a
        // repeated id would name one upload twice. Refuse it up front.
        let mut seen = std::collections::HashSet::with_capacity(request.upload_ids.len());
        if let Some(repeated) = request.upload_ids.iter().find(|id| !seen.insert(**id)) {
            return Ok(MediaSendAdmission::DuplicateUpload(*repeated));
        }
        let mut tx = self.pool.begin().await?;
        let mut tries = 0;
        let row = loop {
            if let Some(row) = lock_send(&mut tx, request).await? {
                break row;
            }
            if request.retry_of.is_some() {
                tx.rollback().await?;
                return Ok(MediaSendAdmission::Conflict(
                    MediaSendConflict::NoAcceptedAttempt,
                ));
            }
            // Each pass that ends here lost to another admission that
            // inserted the row and then abandoned it before this lock was
            // granted. Bounded, so a pathological run cannot hold the
            // transaction open indefinitely.
            tries += 1;
            if tries > ADMISSION_TRIES {
                tx.rollback().await?;
                return Ok(MediaSendAdmission::Contended);
            }
            let send_id = Uuid::new_v4();
            let inserted = sqlx_core::query::query(
                "INSERT INTO media_sends \
                   (send_id, account_id, room_id, txn_id, matrix_user_id, homeserver_url, \
                    device_id, fingerprint, state, provisional_attempt, provisional_selector) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'admitting', 1, 0) \
                 ON CONFLICT (account_id, room_id, txn_id) DO NOTHING",
            )
            .bind(send_id)
            .bind(request.account_id)
            .bind(request.room_id)
            .bind(request.txn_id)
            .bind(&request.identity.matrix_user_id)
            .bind(&request.identity.homeserver_url)
            .bind(&request.identity.device_id)
            .bind(&request.fingerprint[..])
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if inserted == 1 {
                return reserve(tx, request, send_id, 1).await;
            }
            // Another admission inserted it first: lock it, which waits for
            // that admission's commit. If it abandoned the row meanwhile,
            // the lock finds nothing and this pass inserts again.
        };
        let outcome = admission_for(&row, request);
        // A retry of an attempt rejected after its marker: if its event was
        // stored after all, the send is `sent` and takes no retry.
        if matches!(outcome, Admit::Reserve { .. }) && row.reconciliation_open {
            if let Some(event_id) = seen_event(&mut tx, row.send_id).await? {
                let record = settle_reconciled(&mut tx, &row, &event_id).await?;
                tx.commit().await?;
                return Ok(MediaSendAdmission::Reconciled(Box::new(record)));
            }
        }
        match outcome {
            Admit::Reserve { attempt } => {
                let selector = request.retry_of.unwrap_or(0);
                sqlx_core::query::query(
                    "UPDATE media_sends \
                     SET provisional_attempt = $2, provisional_selector = $3 \
                     WHERE send_id = $1",
                )
                .bind(row.send_id)
                .bind(attempt)
                .bind(selector)
                .execute(&mut *tx)
                .await?;
                reserve(tx, request, row.send_id, attempt).await
            }
            Admit::Answer(answer) => {
                tx.rollback().await?;
                Ok(answer)
            }
        }
    }

    /// What [`begin_media_send_admission`](Self::begin_media_send_admission)
    /// would answer without reserving anything, for when admission is full
    /// (ADR 0143 section 5: a retry that looks up an accepted send needs no
    /// slot). `None` when the request would reserve an attempt: a new
    /// transaction, or a retry the send can take. Reads without locking and
    /// claims nothing, so the answer can be stale by the time it is used.
    pub async fn lookup_media_send_admission(
        &self,
        request: &MediaSendAdmissionRequest<'_>,
    ) -> Result<Option<MediaSendAdmission>, StoreError> {
        let sql = format!(
            "SELECT {RECORD_COLUMNS} FROM media_sends \
             WHERE account_id = $1 AND room_id = $2 AND txn_id = $3"
        );
        let row = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(request.account_id)
            .bind(request.room_id)
            .bind(request.txn_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(request
                .retry_of
                .is_some()
                .then_some(MediaSendAdmission::Conflict(
                    MediaSendConflict::NoAcceptedAttempt,
                )));
        };
        Ok(match admission_for(&row, request) {
            Admit::Reserve { .. } => None,
            Admit::Answer(answer) => Some(answer),
        })
    }

    /// Commit an admission: the attempt becomes the send's current one and
    /// enters the queue, with its validated request and normalised client
    /// thumbnail. `None` if the attempt is no longer provisional, or if the
    /// account is no longer `active` on the device in `identity`: a logout
    /// began, and perhaps a login after it, while the admission ran. The
    /// caller abandons the reservation.
    pub async fn accept_media_send(
        &self,
        acceptance: &MediaSendAcceptance<'_>,
    ) -> Result<Option<MediaSendRecord>, StoreError> {
        let mut tx = self.pool.begin().await?;
        if !session_current(
            &mut tx,
            acceptance.send_id,
            Some(&acceptance.identity.device_id),
        )
        .await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let thumbnail = acceptance.thumbnail;
        let sql = format!(
            "UPDATE media_sends SET \
               attempt = $2, state = 'queued', \
               accepted_selectors = array_append(accepted_selectors, provisional_selector), \
               provisional_attempt = NULL, provisional_selector = NULL, \
               matrix_user_id = $3, homeserver_url = $4, device_id = $5, \
               request = $6, thumbnail = $7, thumbnail_mimetype = $8, \
               thumbnail_width = $9, thumbnail_height = $10, \
               queue_deadline = now() + make_interval(secs => $11), \
               dispatched_attempt = NULL, event_id = NULL, error_code = NULL, \
               retry_allowed = false, reconciliation_open = false, \
               observed_event_id = NULL, settled_at = NULL, revision = revision + 1 \
             WHERE send_id = $1 AND provisional_attempt = $2 \
             RETURNING {RECORD_COLUMNS}"
        );
        let row = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(acceptance.send_id)
            .bind(acceptance.attempt)
            .bind(&acceptance.identity.matrix_user_id)
            .bind(&acceptance.identity.homeserver_url)
            .bind(&acceptance.identity.device_id)
            .bind(acceptance.request)
            .bind(thumbnail.map(|t| t.bytes.as_slice()))
            .bind(thumbnail.map(|t| t.mimetype.as_str()))
            .bind(thumbnail.map(|t| dimension(t.width)))
            .bind(thumbnail.map(|t| dimension(t.height)))
            .bind(acceptance.queue_window.as_secs_f64())
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Give up a provisional attempt: release its uploads and remove the
    /// reservation, deleting the transaction's row if no attempt was ever
    /// accepted. Returns whether there was such an attempt.
    pub async fn abandon_media_send_admission(
        &self,
        send_id: Uuid,
        attempt: i32,
    ) -> Result<bool, StoreError> {
        let mut tx = self.pool.begin().await?;
        let held: Option<(i32,)> = sqlx_core::query_as::query_as(
            "SELECT attempt FROM media_sends \
             WHERE send_id = $1 AND provisional_attempt = $2 FOR UPDATE",
        )
        .bind(send_id)
        .bind(attempt)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((accepted,)) = held else {
            tx.rollback().await?;
            return Ok(false);
        };
        release_claims(&mut tx, send_id, attempt, None).await?;
        let sql = if accepted == 0 {
            "DELETE FROM media_sends WHERE send_id = $1"
        } else {
            "UPDATE media_sends \
             SET provisional_attempt = NULL, provisional_selector = NULL \
             WHERE send_id = $1"
        };
        sqlx_core::query::query(sql)
            .bind(send_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Boot recovery, before admission or workers start (ADR 0143 section 2).
    ///
    /// In one transaction, every abandoned admission's uploads are released
    /// and its reservation removed, deleting rows whose initial request was
    /// never accepted. Then each attempt a restart interrupted is queued
    /// again with a new queue deadline if it had not reached its dispatch
    /// marker, and settled as `outcome_unknown` if it had.
    ///
    /// Last, it finishes what a logout left part way, before any account can
    /// resume work: every account that is not `active` has its queued
    /// attempts failed, its uploads released for at most `retry_retention`,
    /// and, once the stored events have been looked for, its reconciliation
    /// closed.
    pub async fn recover_media_sends(
        &self,
        queue_window: Duration,
        retry_retention: Duration,
    ) -> Result<MediaSendRecovery, StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx_core::query::query(
            "UPDATE media_uploads u \
             SET state = 'staged', send_id = NULL, send_attempt = NULL \
             FROM media_sends s \
             WHERE u.send_id = s.send_id AND u.send_attempt = s.provisional_attempt",
        )
        .execute(&mut *tx)
        .await?;
        let deleted = sqlx_core::query::query("DELETE FROM media_sends WHERE state = 'admitting'")
            .execute(&mut *tx)
            .await?
            .rows_affected();
        let cleared = sqlx_core::query::query(
            "UPDATE media_sends SET provisional_attempt = NULL, provisional_selector = NULL \
             WHERE provisional_attempt IS NOT NULL",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;

        let sql = format!(
            "UPDATE media_sends SET state = 'queued', \
               queue_deadline = now() + make_interval(secs => $1), revision = revision + 1 \
             WHERE state IN ('uploading', 'sending') \
               AND dispatched_attempt IS DISTINCT FROM attempt \
             RETURNING {RECORD_COLUMNS}"
        );
        let requeued = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(queue_window.as_secs_f64())
            .fetch_all(&self.pool)
            .await?;
        let dispatched: Vec<(Uuid, i32)> = sqlx_core::query_as::query_as(
            "SELECT send_id, attempt FROM media_sends \
             WHERE state = 'sending' AND dispatched_attempt = attempt",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut settled = Vec::with_capacity(dispatched.len());
        for (send_id, attempt) in dispatched {
            if let Some(send) = self
                .settle_from(
                    send_id,
                    attempt,
                    &["sending"],
                    MediaSendSettlement::OutcomeUnknown,
                    Duration::ZERO,
                )
                .await?
            {
                settled.push(send);
            }
        }
        // Unlike the sweep below, finishing a logout is not best effort.
        // Nothing later does it again before a login can make the account
        // `active`. Each step is one statement over the logged-out accounts'
        // rows, with no single send to skip. So a failure here is a failing
        // database, like one in the steps above, and Axon does not start.
        // Without this step, a queued attempt of a logged-out account would
        // wait for a sync that never comes, or run under the next session.
        let failed = self
            .fail_queued_media_sends_at_logout(None, retry_retention)
            .await?;
        // Best effort: the maintenance pass runs the same sweep soon after
        // boot, and a sweep that cannot finish must not keep Axon from
        // starting, nor lose the settlements above. Closing leaves open any
        // send whose event is stored, for that pass to settle.
        let reconciled = match self.reconcile_media_sends_from_events(None).await {
            Ok(reconciled) => reconciled,
            Err(error) => {
                tracing::warn!(reason = error.diagnostic_reason(), "async media send: looking for the events of open sends at boot failed; the maintenance pass will retry");
                Vec::new()
            }
        };
        // Not best effort, as above: left open, a send could still be settled
        // by the next session's sync, which the close exists to prevent.
        let closed = self.close_media_send_reconciliation(None).await?;
        let requeued = requeued
            .into_iter()
            .filter(|record| {
                !failed
                    .iter()
                    .any(|settled| settled.record.send_id == record.send_id)
            })
            .collect();
        Ok(MediaSendRecovery {
            abandoned: deleted + cleared,
            requeued,
            dispatched: settled,
            reconciled,
            logged_out: MediaSendLogout {
                failed,
                interrupted: Vec::new(),
                reconciled: Vec::new(),
                closed,
            },
        })
    }

    /// How many sends are queued or running: what counts against the
    /// admission limit at boot, after [`recover_media_sends`](Self::recover_media_sends).
    pub async fn count_active_media_sends(&self) -> Result<i64, StoreError> {
        let (count,): (i64,) =
            sqlx_core::query_as::query_as("SELECT count(*) FROM media_sends WHERE state = ANY($1)")
                .bind(ACTIVE)
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    /// Every queued attempt, oldest first.
    pub async fn list_queued_media_sends(&self) -> Result<Vec<QueuedMediaSend>, StoreError> {
        let rows = sqlx_core::query::query(
            "SELECT send_id, account_id, attempt, queue_deadline FROM media_sends \
             WHERE state = 'queued' ORDER BY queue_deadline, send_id",
        )
        .try_map(|row: PgRow| {
            Ok(QueuedMediaSend {
                send_id: row.try_get("send_id")?,
                account_id: row.try_get("account_id")?,
                attempt: row.try_get("attempt")?,
                queue_deadline: row.try_get("queue_deadline")?,
            })
        })
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Claim a queued attempt for a worker: it becomes `uploading`. `None`
    /// if another worker took it, it was settled, or its queue deadline has
    /// passed, so each job is claimed once.
    pub async fn start_media_send(
        &self,
        send_id: Uuid,
        attempt: i32,
    ) -> Result<Option<MediaSendJob>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "UPDATE media_sends SET state = 'uploading', revision = revision + 1 \
             WHERE send_id = $1 AND attempt = $2 AND state = 'queued' \
               AND queue_deadline > now() \
             RETURNING {RECORD_COLUMNS}, request, thumbnail, thumbnail_mimetype, \
               thumbnail_width, thumbnail_height"
        );
        let row = sqlx_core::query::query(&sql)
            .bind(send_id)
            .bind(attempt)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let record = <MediaSendRecord as sqlx_core::from_row::FromRow<PgRow>>::from_row(&row)?;
        let request: Option<serde_json::Value> = row.try_get("request")?;
        let thumbnail = thumbnail_from_row(&row)?;
        let sql = format!(
            "SELECT {MEDIA_UPLOAD_COLUMNS} FROM media_uploads \
             WHERE send_id = $1 AND send_attempt = $2"
        );
        let uploads = sqlx_core::query_as::query_as::<Postgres, MediaUpload>(&sql)
            .bind(send_id)
            .bind(attempt)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(MediaSendJob {
            record,
            request: request.unwrap_or(serde_json::Value::Null),
            thumbnail,
            uploads,
        }))
    }

    /// The attempt's media are uploaded: it becomes `sending`. `None` if the
    /// attempt is not `uploading`.
    pub async fn media_send_uploaded(
        &self,
        send_id: Uuid,
        attempt: i32,
    ) -> Result<Option<MediaSendRecord>, StoreError> {
        let sql = format!(
            "UPDATE media_sends SET state = 'sending', revision = revision + 1 \
             WHERE send_id = $1 AND attempt = $2 AND state = 'uploading' \
             RETURNING {RECORD_COLUMNS}"
        );
        let row = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(send_id)
            .bind(attempt)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    /// Commit the dispatch marker for an attempt that is `sending` and has
    /// none. Unless it is [`Written`](MediaSendMarker::Written), the
    /// room-event request must not be transmitted. It is not written once
    /// the account is no longer `active` on the device that accepted the
    /// attempt: logout blocks new event requests (ADR 0143 section 2), and a
    /// login after it is another device.
    pub async fn mark_media_send_dispatched(
        &self,
        send_id: Uuid,
        attempt: i32,
    ) -> Result<MediaSendMarker, StoreError> {
        let mut tx = self.pool.begin().await?;
        if !session_current(&mut tx, send_id, None).await? {
            tx.rollback().await?;
            return Ok(MediaSendMarker::SessionEnded);
        }
        let marked = sqlx_core::query::query(
            "UPDATE media_sends SET dispatched_attempt = $2 \
             WHERE send_id = $1 AND attempt = $2 AND state = 'sending' \
               AND dispatched_attempt IS NULL",
        )
        .bind(send_id)
        .bind(attempt)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(if marked == 1 {
            MediaSendMarker::Written
        } else {
            MediaSendMarker::NotSending
        })
    }

    /// Settle an active attempt and its uploads in one transaction (ADR 0143
    /// section 2). `sent` and `outcome_unknown` consume the uploads; `failed`
    /// releases them for a retry, expiring no later than `retry_retention`
    /// from now (section 6). `None` if the attempt is not active, as when
    /// it was settled already.
    ///
    /// `failed` is the caller's claim that the event was never stored: a
    /// failure before the event request, or an explicit rejection of it. It
    /// settles any active attempt. `sent` and `outcome_unknown` say the event
    /// request was transmitted, so they settle only a `sending` attempt whose
    /// dispatch marker is written; for any other attempt they are `None` and
    /// change nothing.
    ///
    /// An attempt whose marker is written settles `sent` if its event is
    /// stored already, whatever the caller reports: positive evidence wins
    /// over an unknown outcome, and over a rejection too, since the event is
    /// in the room and a retry would send it twice.
    pub async fn settle_media_send(
        &self,
        send_id: Uuid,
        attempt: i32,
        settlement: MediaSendSettlement<'_>,
        retry_retention: Duration,
    ) -> Result<Option<SettledMediaSend>, StoreError> {
        let from = match settlement {
            MediaSendSettlement::Failed { .. } => ACTIVE,
            MediaSendSettlement::Sent { .. } | MediaSendSettlement::OutcomeUnknown => &["sending"],
        };
        self.settle_from(send_id, attempt, from, settlement, retry_retention)
            .await
    }

    /// Fail every queued attempt whose queue deadline has passed, as a
    /// retryable `queue_timeout` (ADR 0143 section 5).
    pub async fn expire_queued_media_sends(
        &self,
        retry_retention: Duration,
    ) -> Result<Vec<SettledMediaSend>, StoreError> {
        let expired: Vec<(Uuid, i32)> = sqlx_core::query_as::query_as(
            "SELECT send_id, attempt FROM media_sends \
             WHERE state = 'queued' AND queue_deadline <= now()",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut settled = Vec::with_capacity(expired.len());
        for (send_id, attempt) in expired {
            if let Some(send) = self
                .settle_from(
                    send_id,
                    attempt,
                    &["queued"],
                    MediaSendSettlement::Failed {
                        error_code: QUEUE_TIMEOUT,
                        retry_allowed: true,
                    },
                    retry_retention,
                )
                .await?
            {
                settled.push(send);
            }
        }
        Ok(settled)
    }

    /// Fail every queued attempt of `account_id`, or of every account when
    /// `None`, whose account is not `active`: a retryable
    /// `account_unavailable`, its uploads released for no longer than
    /// `retry_retention` (ADR 0143 section 2). A retry after the next login
    /// runs under the session current then. An attempt a worker has started
    /// is not queued, and is left to that worker.
    pub async fn fail_queued_media_sends_at_logout(
        &self,
        account_id: Option<Uuid>,
        retry_retention: Duration,
    ) -> Result<Vec<SettledMediaSend>, StoreError> {
        let queued: Vec<(Uuid, i32)> = sqlx_core::query_as::query_as(
            "SELECT s.send_id, s.attempt FROM media_sends s \
               JOIN accounts a ON a.account_id = s.account_id \
             WHERE s.state = 'queued' AND a.state <> 'active' \
               AND ($1::uuid IS NULL OR s.account_id = $1)",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await?;
        let mut settled = Vec::with_capacity(queued.len());
        for (send_id, attempt) in queued {
            if let Some(send) = self
                .settle_from(
                    send_id,
                    attempt,
                    &["queued"],
                    MediaSendSettlement::Failed {
                        error_code: ACCOUNT_UNAVAILABLE,
                        retry_allowed: true,
                    },
                    retry_retention,
                )
                .await?
            {
                settled.push(send);
            }
        }
        Ok(settled)
    }

    /// How many of the account's sends sync evidence could still settle:
    /// `outcome_unknown`, `failed` after its dispatch marker, or `sending`
    /// after it. Logout waits a few seconds for these (ADR 0143 section 2).
    pub async fn count_unresolved_media_sends(&self, account_id: Uuid) -> Result<i64, StoreError> {
        let (count,): (i64,) = sqlx_core::query_as::query_as(
            "SELECT count(*) FROM media_sends \
             WHERE account_id = $1 \
               AND (reconciliation_open \
                 OR (state = 'sending' AND dispatched_attempt IS NOT DISTINCT FROM attempt))",
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// Close reconciliation for good on the open sends of `account_id`, or
    /// of every account when `None`, whose account is not `active`: the
    /// session that could see their events is ending or gone (ADR 0143
    /// section 2). Each closed send's revision increases.
    ///
    /// A send whose event is stored already stays open: the event was seen
    /// before logout, and the sweep
    /// ([`reconcile_media_sends_from_events`](Self::reconcile_media_sends_from_events),
    /// which callers run first) settles it `sent`, now or on a later pass.
    /// An `active` account is never touched. A send ingest is reconciling
    /// holds its row lock, so this waits for it; one closed first stays
    /// closed, and later evidence changes nothing.
    pub async fn close_media_send_reconciliation(
        &self,
        account_id: Option<Uuid>,
    ) -> Result<Vec<MediaSendRecord>, StoreError> {
        let sql = format!(
            "UPDATE media_sends s SET reconciliation_open = false, revision = s.revision + 1 \
             FROM accounts a \
             WHERE a.account_id = s.account_id AND a.state <> 'active' \
               AND s.reconciliation_open AND ($1::uuid IS NULL OR s.account_id = $1) \
               AND {} IS NULL \
             RETURNING {}",
            evidence_sql("$2", "$3", "s.settled_at"),
            qualified_record_columns("s")
        );
        let closed = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(account_id)
            .bind(MATRIX_TRANSACTION_PREFIX)
            .bind(EVIDENCE_CLOCK_SKEW_MS)
            .fetch_all(&self.pool)
            .await?;
        Ok(closed)
    }

    /// Settle an account's sends at logout, after its sync has stopped
    /// (ADR 0143 section 2): fail its queued attempts, and its `uploading`
    /// or `sending` attempts before their dispatch marker, as a retryable
    /// `account_unavailable`; settle any attempt still `sending` after its
    /// marker as `outcome_unknown`; settle `sent` every open send whose event
    /// is stored; and close reconciliation on the rest. Does nothing while
    /// the account is `active`. Idempotent: a logout run again, or boot,
    /// finishes one that stopped part way.
    ///
    /// The worker normally settles its own attempt before this runs. One
    /// that has not, as when it was still rebuilding the attempt or retrying
    /// its settlement, finds every active state settled here: its claims are
    /// released or consumed already, it can write no marker, and its own
    /// outcome is lost.
    pub async fn settle_media_sends_at_logout(
        &self,
        account_id: Uuid,
        retry_retention: Duration,
    ) -> Result<MediaSendLogout, StoreError> {
        let state: Option<(String,)> =
            sqlx_core::query_as::query_as("SELECT state FROM accounts WHERE account_id = $1")
                .bind(account_id)
                .fetch_optional(&self.pool)
                .await?;
        if !matches!(state, Some((ref state,)) if state != "active") {
            return Ok(MediaSendLogout::default());
        }
        let mut failed = self
            .fail_queued_media_sends_at_logout(Some(account_id), retry_retention)
            .await?;
        let undispatched: Vec<(Uuid, i32)> = sqlx_core::query_as::query_as(
            "SELECT s.send_id, s.attempt FROM media_sends s \
               JOIN accounts a ON a.account_id = s.account_id \
             WHERE s.account_id = $1 AND a.state <> 'active' \
               AND s.state IN ('uploading', 'sending') \
               AND s.dispatched_attempt IS DISTINCT FROM s.attempt",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await?;
        for (send_id, attempt) in undispatched {
            // No marker can be written now, so this attempt sent nothing.
            if let Some(send) = self
                .settle_from(
                    send_id,
                    attempt,
                    &["uploading", "sending"],
                    MediaSendSettlement::Failed {
                        error_code: ACCOUNT_UNAVAILABLE,
                        retry_allowed: true,
                    },
                    retry_retention,
                )
                .await?
            {
                failed.push(send);
            }
        }
        if self.count_unresolved_media_sends(account_id).await? == 0 {
            return Ok(MediaSendLogout {
                failed,
                ..MediaSendLogout::default()
            });
        }
        let dispatched: Vec<(Uuid, i32)> = sqlx_core::query_as::query_as(
            "SELECT s.send_id, s.attempt FROM media_sends s \
               JOIN accounts a ON a.account_id = s.account_id \
             WHERE s.account_id = $1 AND a.state <> 'active' \
               AND s.state = 'sending' AND s.dispatched_attempt = s.attempt",
        )
        .bind(account_id)
        .fetch_all(&self.pool)
        .await?;
        let mut interrupted = Vec::with_capacity(dispatched.len());
        for (send_id, attempt) in dispatched {
            if let Some(send) = self
                .settle_from(
                    send_id,
                    attempt,
                    &["sending"],
                    MediaSendSettlement::OutcomeUnknown,
                    Duration::ZERO,
                )
                .await?
            {
                interrupted.push(send);
            }
        }
        let reconciled = self
            .reconcile_media_sends_from_events(Some(account_id))
            .await?;
        let closed = self
            .close_media_send_reconciliation(Some(account_id))
            .await?;
        Ok(MediaSendLogout {
            failed,
            interrupted,
            reconciled,
            closed,
        })
    }

    /// Record what sync ingest saw (ADR 0143 section 2). The evidence counts
    /// for the send it names only if it is in the same account and room,
    /// sent by the send's Matrix user, and names the current attempt, which
    /// reached its dispatch marker:
    ///
    /// - an open `outcome_unknown` or `failed` send becomes `sent` with that
    ///   event. An `outcome_unknown` send consumed its uploads when it
    ///   settled. A `failed` one released them for a retry, and they expire;
    ///   a retry being admitted is called off and its claims released.
    /// - a `sending` attempt records the event's ID, so its settlement is
    ///   `sent` even if the event row could not be written.
    ///
    /// The row is locked before its state is read, so this waits for a
    /// settlement in progress: one that looked for the event before ingest
    /// recorded it settles `outcome_unknown` or `failed`, and this then
    /// reconciles that.
    pub async fn reconcile_media_send(
        &self,
        evidence: &MediaSendEvidence<'_>,
    ) -> Result<MediaSendReconciliation, StoreError> {
        let mut tx = self.pool.begin().await?;
        let sql = format!(
            "SELECT {RECORD_COLUMNS} FROM media_sends \
             WHERE send_id = $1 AND account_id = $2 AND room_id = $3 AND attempt > 0 \
             FOR UPDATE"
        );
        let current = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(evidence.send_id)
            .bind(evidence.account_id)
            .bind(evidence.room_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(current) = current else {
            tx.rollback().await?;
            return Ok(MediaSendReconciliation::Unchanged(None));
        };
        let names_attempt = current.identity.matrix_user_id == evidence.sender
            && current.attempt == evidence.attempt
            && current.dispatched_attempt == Some(evidence.attempt);
        let outcome = match current.state {
            MediaSendState::OutcomeUnknown | MediaSendState::Failed
                if names_attempt && current.reconciliation_open =>
            {
                let record = settle_reconciled(&mut tx, &current, evidence.event_id).await?;
                MediaSendReconciliation::Reconciled(Box::new(record))
            }
            MediaSendState::Sending if names_attempt => {
                let sql = format!(
                    "UPDATE media_sends SET observed_event_id = $2 WHERE send_id = $1 \
                     RETURNING {RECORD_COLUMNS}"
                );
                let record = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
                    .bind(evidence.send_id)
                    .bind(evidence.event_id)
                    .fetch_one(&mut *tx)
                    .await?;
                MediaSendReconciliation::Observed(Box::new(record))
            }
            _ => {
                tx.rollback().await?;
                return Ok(MediaSendReconciliation::Unchanged(Some(Box::new(current))));
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// Settle as `sent` every open send whose event the store holds, for one
    /// account or for all: evidence that ingest stored but did not record,
    /// as when [`reconcile_media_send`](Self::reconcile_media_send) failed.
    /// Each send found is reconciled as ingest would, under its row lock.
    /// A send that fails to reconcile is logged and left for the next pass;
    /// the others are still reconciled and returned.
    pub async fn reconcile_media_sends_from_events(
        &self,
        account_id: Option<Uuid>,
    ) -> Result<Vec<MediaSendRecord>, StoreError> {
        let evidence = evidence_sql("$2", "$3", "s.settled_at");
        let sql = format!(
            "SELECT * FROM (SELECT s.send_id, s.account_id, s.room_id, s.matrix_user_id, \
                   s.attempt, {evidence} AS found_event_id \
                 FROM media_sends s \
                 WHERE s.reconciliation_open AND ($1::uuid IS NULL OR s.account_id = $1)) found \
             WHERE found_event_id IS NOT NULL"
        );
        let found: Vec<(Uuid, Uuid, String, String, i32, String)> =
            sqlx_core::query_as::query_as(&sql)
                .bind(account_id)
                .bind(MATRIX_TRANSACTION_PREFIX)
                .bind(EVIDENCE_CLOCK_SKEW_MS)
                .fetch_all(&self.pool)
                .await?;
        let mut reconciled = Vec::with_capacity(found.len());
        for (send_id, account_id, room_id, sender, attempt, event_id) in found {
            let evidence = MediaSendEvidence {
                account_id,
                room_id: &room_id,
                sender: &sender,
                send_id,
                attempt,
                event_id: &event_id,
            };
            match self.reconcile_media_send(&evidence).await {
                Ok(MediaSendReconciliation::Reconciled(record)) => reconciled.push(*record),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%account_id, room_id, %send_id, attempt, reason = error.diagnostic_reason(), "async media send: reconciling from its stored event failed; the next pass will retry");
                }
            }
        }
        Ok(reconciled)
    }

    /// A send's status, for its account and room. A send still being
    /// admitted for the first time is not visible.
    pub async fn get_media_send(
        &self,
        account_id: Uuid,
        room_id: &str,
        send_id: Uuid,
    ) -> Result<Option<MediaSendRecord>, StoreError> {
        let sql = format!(
            "SELECT {RECORD_COLUMNS} FROM media_sends \
             WHERE send_id = $1 AND account_id = $2 AND room_id = $3 AND attempt > 0"
        );
        let row = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(send_id)
            .bind(account_id)
            .bind(room_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    async fn settle_from(
        &self,
        send_id: Uuid,
        attempt: i32,
        from: &[&str],
        settlement: MediaSendSettlement<'_>,
        retry_retention: Duration,
    ) -> Result<Option<SettledMediaSend>, StoreError> {
        // Only a failure can settle an attempt whose event request was never
        // transmitted, and the marker precedes every transmission.
        let needs_marker = !matches!(settlement, MediaSendSettlement::Failed { .. });
        let mut tx = self.pool.begin().await?;
        let held: Option<(Option<i32>,)> = sqlx_core::query_as::query_as(
            "SELECT dispatched_attempt FROM media_sends \
             WHERE send_id = $1 AND attempt = $2 AND state = ANY($3) \
               AND (NOT $4 OR dispatched_attempt = attempt) \
             FOR UPDATE",
        )
        .bind(send_id)
        .bind(attempt)
        .bind(from)
        .bind(needs_marker)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((marker,)) = held else {
            tx.rollback().await?;
            return Ok(None);
        };
        // A seen event proves the dispatched attempt reached the room.
        // Ingest commits the event, then locks this row to record it. If it
        // locked the row first, what it recorded is found here; if not, it
        // waits for this settlement and reconciles the `outcome_unknown` or
        // `failed` it leaves open.
        let observed: Option<String> =
            if marker == Some(attempt) && !matches!(settlement, MediaSendSettlement::Sent { .. }) {
                seen_event(&mut tx, send_id).await?
            } else {
                None
            };
        let settlement = match observed.as_deref() {
            Some(event_id) => MediaSendSettlement::Sent { event_id },
            None => settlement,
        };
        let (state, event_id, error_code, retry_allowed) = match settlement {
            MediaSendSettlement::Sent { event_id } => ("sent", Some(event_id), None, false),
            MediaSendSettlement::Failed {
                error_code,
                retry_allowed,
            } => ("failed", None, Some(error_code), retry_allowed),
            MediaSendSettlement::OutcomeUnknown => ("outcome_unknown", None, None, false),
        };
        let sql = format!(
            "UPDATE media_sends SET \
               state = $2, event_id = $3, error_code = $4, retry_allowed = $5, \
               reconciliation_open = ($2 = 'outcome_unknown' \
                 OR ($2 = 'failed' AND dispatched_attempt IS NOT DISTINCT FROM attempt)), \
               observed_event_id = NULL, request = NULL, thumbnail = NULL, thumbnail_mimetype = NULL, \
               thumbnail_width = NULL, thumbnail_height = NULL, queue_deadline = NULL, \
               settled_at = now(), revision = revision + 1 \
             WHERE send_id = $1 \
             RETURNING {RECORD_COLUMNS}"
        );
        let record = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
            .bind(send_id)
            .bind(state)
            .bind(event_id)
            .bind(error_code)
            .bind(retry_allowed)
            .fetch_one(&mut *tx)
            .await?;
        let (consumed, released) = match settlement {
            MediaSendSettlement::Failed { .. } => (
                Vec::new(),
                release_claims(&mut tx, send_id, attempt, Some(retry_retention)).await?,
            ),
            _ => {
                let sql = format!(
                    "DELETE FROM media_uploads WHERE send_id = $1 AND send_attempt = $2 \
                     RETURNING {MEDIA_UPLOAD_COLUMNS}"
                );
                let consumed = sqlx_core::query_as::query_as::<Postgres, MediaUpload>(&sql)
                    .bind(send_id)
                    .bind(attempt)
                    .fetch_all(&mut *tx)
                    .await?;
                (consumed, Vec::new())
            }
        };
        tx.commit().await?;
        Ok(Some(SettledMediaSend {
            record,
            consumed,
            released,
        }))
    }
}

enum Admit {
    Reserve { attempt: i32 },
    Answer(MediaSendAdmission),
}

/// ADR 0143 section 2's rules for a request against its transaction's row.
fn admission_for(row: &MediaSendRecord, request: &MediaSendAdmissionRequest<'_>) -> Admit {
    use MediaSendAdmission::{Conflict, Existing, InProgress};
    if row.fingerprint != request.fingerprint[..] {
        return Admit::Answer(Conflict(MediaSendConflict::Fingerprint));
    }
    let selector = request.retry_of.unwrap_or(0);
    if row.state == MediaSendState::Admitting {
        return Admit::Answer(match request.retry_of {
            None => InProgress {
                send_id: row.send_id,
            },
            Some(_) => Conflict(MediaSendConflict::NoAcceptedAttempt),
        });
    }
    if selector == 0 || row.accepted_selectors.contains(&selector) {
        return Admit::Answer(Existing(Box::new(row.clone())));
    }
    if row
        .provisional
        .is_some_and(|(_, running)| running == selector)
    {
        return Admit::Answer(InProgress {
            send_id: row.send_id,
        });
    }
    if row.state != MediaSendState::Failed || !row.retry_allowed {
        return Admit::Answer(Existing(Box::new(row.clone())));
    }
    if selector != row.attempt || row.provisional.is_some() {
        return Admit::Answer(Conflict(MediaSendConflict::StaleRetry));
    }
    Admit::Reserve {
        attempt: row.attempt + 1,
    }
}

/// [`RECORD_COLUMNS`], each qualified by the table alias `alias`, for a
/// statement that joins another table with columns of the same names.
fn qualified_record_columns(alias: &str) -> String {
    RECORD_COLUMNS
        .split(',')
        .map(|column| format!("{alias}.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the account of `send_id` is `active` on `device_id`, or when
/// `None` on the device the send's current attempt was accepted under,
/// holding a share lock on the account row for the rest of `tx`. Logging out
/// changes that row's state first, so it waits for a transaction that found
/// the session current, and every later one finds it is not (ADR 0143
/// section 2). A login after the logout stores a new device, so an
/// admission or attempt of the old session still fails.
async fn session_current(
    tx: &mut PgConnection,
    send_id: Uuid,
    device_id: Option<&str>,
) -> Result<bool, StoreError> {
    let row: Option<(bool,)> = sqlx_core::query_as::query_as(
        "SELECT COALESCE(a.state = 'active' AND a.device_id = COALESCE($2, s.device_id), false) \
         FROM media_sends s \
           JOIN accounts a ON a.account_id = s.account_id \
         WHERE s.send_id = $1 \
         FOR SHARE OF a",
    )
    .bind(send_id)
    .bind(device_id)
    .fetch_optional(tx)
    .await?;
    Ok(matches!(row, Some((true,))))
}

/// The transaction's row, locked for the rest of `tx`.
async fn lock_send(
    tx: &mut PgConnection,
    request: &MediaSendAdmissionRequest<'_>,
) -> Result<Option<MediaSendRecord>, StoreError> {
    let sql = format!(
        "SELECT {RECORD_COLUMNS} FROM media_sends \
         WHERE account_id = $1 AND room_id = $2 AND txn_id = $3 FOR UPDATE"
    );
    let row = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
        .bind(request.account_id)
        .bind(request.room_id)
        .bind(request.txn_id)
        .fetch_optional(tx)
        .await?;
    Ok(row)
}

/// Claim every upload for `(send_id, attempt)` and commit, or roll back and
/// name one that could not be claimed.
async fn reserve(
    mut tx: sqlx_core::transaction::Transaction<'_, Postgres>,
    request: &MediaSendAdmissionRequest<'_>,
    send_id: Uuid,
    attempt: i32,
) -> Result<MediaSendAdmission, StoreError> {
    let sql = format!(
        "UPDATE media_uploads SET state = 'sending', send_id = $3, send_attempt = $4 \
         WHERE account_id = $1 AND upload_id = ANY($2) AND state = 'staged' \
           AND expires_at > now() \
         RETURNING {MEDIA_UPLOAD_COLUMNS}"
    );
    let claimed = sqlx_core::query_as::query_as::<Postgres, MediaUpload>(&sql)
        .bind(request.account_id)
        .bind(request.upload_ids)
        .bind(send_id)
        .bind(attempt)
        .fetch_all(&mut *tx)
        .await?;
    let mut uploads = Vec::with_capacity(request.upload_ids.len());
    for id in request.upload_ids {
        match claimed.iter().find(|row| row.upload_id == *id) {
            Some(row) => uploads.push(row.clone()),
            None => {
                tx.rollback().await?;
                return Ok(MediaSendAdmission::UploadUnavailable(*id));
            }
        }
    }
    tx.commit().await?;
    Ok(MediaSendAdmission::Reserved {
        send_id,
        attempt,
        uploads,
    })
}

/// The event that proves the dispatched attempt of `send_id` reached its
/// room, if one was seen: the ID ingest recorded while the attempt was
/// `sending`, or a stored event.
async fn seen_event(tx: &mut PgConnection, send_id: Uuid) -> Result<Option<String>, StoreError> {
    let sql = format!(
        "SELECT COALESCE(s.observed_event_id, {}) FROM media_sends s WHERE s.send_id = $1",
        evidence_sql("$2", "$3", "now()")
    );
    let (event_id,): (Option<String>,) = sqlx_core::query_as::query_as(&sql)
        .bind(send_id)
        .bind(MATRIX_TRANSACTION_PREFIX)
        .bind(EVIDENCE_CLOCK_SKEW_MS)
        .fetch_one(tx)
        .await?;
    Ok(event_id)
}

/// Settle an open `outcome_unknown` or `failed` send, locked in `tx`, as
/// `sent` with `event_id`. A retry being admitted is called off: its claims
/// are released and its reservation removed, so accepting it finds nothing.
async fn settle_reconciled(
    tx: &mut PgConnection,
    current: &MediaSendRecord,
    event_id: &str,
) -> Result<MediaSendRecord, StoreError> {
    if let Some((provisional, _)) = current.provisional {
        release_claims(&mut *tx, current.send_id, provisional, None).await?;
    }
    let sql = format!(
        "UPDATE media_sends SET state = 'sent', event_id = $2, error_code = NULL, \
           retry_allowed = false, reconciliation_open = false, \
           provisional_attempt = NULL, provisional_selector = NULL, \
           revision = revision + 1 \
         WHERE send_id = $1 \
         RETURNING {RECORD_COLUMNS}"
    );
    let record = sqlx_core::query_as::query_as::<Postgres, MediaSendRecord>(&sql)
        .bind(current.send_id)
        .bind(event_id)
        .fetch_one(tx)
        .await?;
    Ok(record)
}

/// Release an attempt's claimed uploads back to `staged`, capping their
/// expiry at `retention` from now when given.
async fn release_claims(
    tx: &mut PgConnection,
    send_id: Uuid,
    attempt: i32,
    retention: Option<Duration>,
) -> Result<Vec<MediaUpload>, StoreError> {
    let sql = format!(
        "UPDATE media_uploads SET state = 'staged', send_id = NULL, send_attempt = NULL, \
           expires_at = CASE WHEN $3::float8 IS NULL THEN expires_at \
             ELSE LEAST(expires_at, now() + make_interval(secs => $3::float8)) END \
         WHERE send_id = $1 AND send_attempt = $2 \
         RETURNING {MEDIA_UPLOAD_COLUMNS}"
    );
    let rows = sqlx_core::query_as::query_as::<Postgres, MediaUpload>(&sql)
        .bind(send_id)
        .bind(attempt)
        .bind(retention.map(|r| r.as_secs_f64()))
        .fetch_all(tx)
        .await?;
    Ok(rows)
}

fn thumbnail_from_row(row: &PgRow) -> Result<Option<MediaSendThumbnail>, sqlx_core::Error> {
    let bytes: Option<Vec<u8>> = row.try_get("thumbnail")?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let width: i32 = row.try_get("thumbnail_width")?;
    let height: i32 = row.try_get("thumbnail_height")?;
    Ok(Some(MediaSendThumbnail {
        bytes,
        mimetype: row.try_get("thumbnail_mimetype")?,
        width: u32::try_from(width).unwrap_or(0),
        height: u32::try_from(height).unwrap_or(0),
    }))
}

/// A thumbnail dimension as a column value. ADR 0142 section 2 bounds them
/// far below `i32::MAX`.
fn dimension(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: MediaSendState, attempt: i32) -> MediaSendRecord {
        MediaSendRecord {
            send_id: Uuid::nil(),
            account_id: Uuid::nil(),
            room_id: "!r:x".into(),
            txn_id: "t".into(),
            identity: MediaSendIdentity {
                matrix_user_id: "@a:x".into(),
                homeserver_url: "https://x".into(),
                device_id: "D".into(),
            },
            fingerprint: vec![7; 32],
            attempt,
            revision: 1,
            state,
            provisional: None,
            accepted_selectors: (0..attempt).collect(),
            queue_deadline: None,
            dispatched_attempt: None,
            event_id: None,
            error_code: None,
            retry_allowed: false,
            reconciliation_open: false,
            settled_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn answer(row: &MediaSendRecord, retry_of: Option<i32>, fingerprint: u8) -> &'static str {
        let identity = row.identity.clone();
        let request = MediaSendAdmissionRequest {
            account_id: Uuid::nil(),
            room_id: "!r:x",
            txn_id: "t",
            identity: &identity,
            fingerprint: &[fingerprint; 32],
            retry_of,
            upload_ids: &[],
        };
        match admission_for(row, &request) {
            Admit::Reserve { .. } => "reserve",
            Admit::Answer(MediaSendAdmission::Existing(_)) => "existing",
            Admit::Answer(MediaSendAdmission::InProgress { .. }) => "in_progress",
            Admit::Answer(MediaSendAdmission::Conflict(MediaSendConflict::Fingerprint)) => {
                "fingerprint"
            }
            Admit::Answer(MediaSendAdmission::Conflict(MediaSendConflict::NoAcceptedAttempt)) => {
                "no_accepted_attempt"
            }
            Admit::Answer(MediaSendAdmission::Conflict(MediaSendConflict::StaleRetry)) => "stale",
            Admit::Answer(_) => "other",
        }
    }

    /// ADR 0143 section 2's table, case by case.
    #[test]
    fn admission_follows_the_retry_rules() {
        use MediaSendState::*;
        // A different message under the same transaction.
        assert_eq!(answer(&record(Queued, 1), None, 8), "fingerprint");
        // The initial request still being admitted: a replay joins it, a
        // retry has nothing to retry.
        let mut admitting = record(Admitting, 0);
        admitting.provisional = Some((1, 0));
        assert_eq!(answer(&admitting, None, 7), "in_progress");
        assert_eq!(answer(&admitting, Some(1), 7), "no_accepted_attempt");
        // Without `retry_of`, always a lookup once accepted.
        for state in [Queued, Uploading, Sending, Sent, Failed, OutcomeUnknown] {
            assert_eq!(answer(&record(state, 1), None, 7), "existing", "{state:?}");
        }
        // A new selector on anything but a retryable failure is a lookup that
        // allocates nothing, including an unknown outcome naming its attempt.
        for state in [Queued, Uploading, Sending, Sent, Failed, OutcomeUnknown] {
            assert_eq!(
                answer(&record(state, 1), Some(1), 7),
                "existing",
                "{state:?}"
            );
        }
        let mut failed = record(Failed, 2);
        failed.retry_allowed = true;
        assert_eq!(answer(&failed, Some(2), 7), "reserve");
        assert_eq!(answer(&failed, Some(3), 7), "stale");
        // An accepted selector is replayed even after later attempts.
        assert_eq!(answer(&failed, Some(1), 7), "existing");
        // A retry already being admitted is joined; another is stale.
        failed.provisional = Some((3, 2));
        assert_eq!(answer(&failed, Some(2), 7), "in_progress");
        failed.accepted_selectors = vec![0];
        assert_eq!(answer(&failed, Some(1), 7), "stale");
    }
}
