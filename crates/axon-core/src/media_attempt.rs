//! One attempt of an asynchronous media send (ADR 0143 sections 2 and 4).
//!
//! The API's worker builds a [`MediaAttempt`] from an accepted job and hands
//! it, with a [`MediaSendLedger`] over the job's durable record, to the SDK
//! gateway. The gateway uploads the media, prepares the event, and asks the
//! ledger to commit the dispatch marker immediately before the room-event
//! request can reach the homeserver. It answers with a
//! [`MediaAttemptOutcome`] the worker settles the job with.
//!
//! These types live here, in the lowest crate, so `axon-api` (the worker) and
//! `axon-sync` (the gateway) share them without depending on each other.

use std::future::Future;
use std::pin::Pin;

use uuid::Uuid;

use crate::link_preview::LinkPreview;
use crate::message::{Formatted, MediaSend, Relation};

/// Everything one attempt sends.
pub struct MediaAttempt<'a> {
    pub send_id: Uuid,
    /// The attempt number, from 1. With `send_id` it names the Matrix
    /// transaction ([`matrix_transaction_id`](Self::matrix_transaction_id)).
    pub attempt: i32,
    /// The Matrix user and device that accepted the attempt. The gateway
    /// refuses to run it under any other.
    pub user_id: &'a str,
    pub device_id: &'a str,
    /// The caption; empty for none.
    pub caption: &'a str,
    pub formatted: Option<Formatted<'a>>,
    pub relation: Relation<'a>,
    /// The request's `url_previews`. `None` when it had none, which is not
    /// the same as an explicit empty list (MSC4095's "no previews").
    pub previews: Option<Vec<LinkPreview>>,
    pub media: MediaSend,
}

impl MediaAttempt<'_> {
    /// The Matrix transaction ID of this attempt's room event. A retried
    /// attempt gets a fresh one; an auth resend within an attempt keeps it.
    pub fn matrix_transaction_id(&self) -> String {
        matrix_transaction_id(self.send_id, self.attempt)
    }
}

/// What the Matrix transaction ID of every asynchronous media send starts
/// with. The store builds the same ID in SQL to find a send's stored event,
/// so it binds this rather than spelling it again.
pub const MATRIX_TRANSACTION_PREFIX: &str = "axon-media-async-";

/// The Matrix transaction ID of one attempt of a send:
/// `axon-media-async-<send_id>-<attempt>` (ADR 0143 section 2).
pub fn matrix_transaction_id(send_id: Uuid, attempt: i32) -> String {
    format!("{MATRIX_TRANSACTION_PREFIX}{send_id}-{attempt}")
}

/// The send and attempt a Matrix transaction ID names, or `None` if it is not
/// one [`matrix_transaction_id`] makes. Only that exact spelling matches, so
/// a client's own transaction ID cannot be taken for one of ours.
pub fn parse_matrix_transaction_id(txn_id: &str) -> Option<(Uuid, i32)> {
    let rest = txn_id.strip_prefix(MATRIX_TRANSACTION_PREFIX)?;
    let (send_id, attempt) = rest.rsplit_once('-')?;
    let send_id = Uuid::parse_str(send_id).ok()?;
    let attempt: i32 = attempt.parse().ok()?;
    (attempt >= 1 && matrix_transaction_id(send_id, attempt) == txn_id)
        .then_some((send_id, attempt))
}

/// What a client sees of an asynchronous media send (ADR 0143 section 1): the
/// `GET` status and the payload of `media_send.updated` on `/v1/ws`. Each
/// change it can see increases `revision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSendStatus {
    pub account_id: Uuid,
    pub room_id: String,
    pub send_id: Uuid,
    pub txn_id: String,
    /// The latest accepted attempt, from 1.
    pub attempt: i32,
    pub revision: i64,
    pub state: MediaSendPhase,
    /// `sent` only.
    pub event_id: Option<String>,
    /// `failed` only: one of [`failure_codes`].
    pub error_code: Option<String>,
    /// `failed` only: whether the client may retry with `retry_of`.
    pub retry_allowed: bool,
    /// `outcome_unknown` only: whether the originating session can still
    /// supply evidence of the event.
    pub reconciliation_open: bool,
}

/// The states of a send a client can see. A send still being admitted for
/// the first time is not visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaSendPhase {
    Queued,
    Uploading,
    Sending,
    Sent,
    Failed,
    OutcomeUnknown,
}

impl MediaSendPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Uploading => "uploading",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }
}

/// A boxed future, as the ledger's methods return.
pub type LedgerFuture<'a> = Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

/// A ledger write that did not happen. Only its kind is logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerError {
    pub kind: &'static str,
}

impl LedgerError {
    /// The dispatch marker was refused because the account is no longer
    /// `active` on the attempt's device: a logout began, and perhaps a login
    /// on another device followed (ADR 0143 section 2).
    pub const SESSION_ENDED: Self = Self {
        kind: "session_ended",
    };
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "media send ledger write failed: {}", self.kind)
    }
}

impl std::error::Error for LedgerError {}

/// The durable record an attempt reports to while it runs.
pub trait MediaSendLedger: Send + Sync + std::fmt::Debug {
    /// Every medium the event will refer to is uploaded, its encryption
    /// checks have passed, and the attempt moves on to sending the event.
    /// Called once, immediately before [`mark_dispatched`](Self::mark_dispatched)
    /// can be.
    fn uploaded(&self) -> LedgerFuture<'_>;

    /// Commit the dispatch marker. Until this succeeds the room-event
    /// request must not reach the transport, and once it has, the attempt is
    /// never dispatched again.
    fn mark_dispatched(&self) -> LedgerFuture<'_>;

    /// Whether new event requests are blocked, as when the account is
    /// logging out. Neither a first transmission nor an auth resend is
    /// allowed then (ADR 0143 section 2).
    fn event_requests_blocked(&self) -> bool {
        false
    }
}

/// The longest a failed attempt's uploads stay staged for its retry (ADR 0143
/// section 6).
pub const RETRY_RETENTION: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// What logging an account out asks of its asynchronous media sends (ADR
/// 0143 section 2). The API's worker implements it and the account
/// lifecycle calls it, so neither crate depends on the other.
pub trait MediaSendsAtLogout: Send + Sync {
    /// Stop the account's active sends at the dispatch boundary, once its
    /// state has left `active`. Its event requests are blocked, auth
    /// resends included, its queued attempts fail, and its running attempts
    /// are cancelled. Returns when they have settled, or after a bound if
    /// one will not. A running attempt cancelled after its dispatch marker
    /// settles `outcome_unknown` with reconciliation open, so the
    /// logout's drain can still find its event.
    fn stop_account(&self, account_id: Uuid) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// How an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaAttemptOutcome {
    Sent {
        event_id: String,
    },
    /// The event was never stored: a failure before the event request, or
    /// a Matrix error that proves the homeserver rejected it.
    Failed(MediaAttemptFailure),
    /// The event request may have been acted on. The send is never
    /// dispatched again.
    OutcomeUnknown,
}

/// A definite failure, as the send's status reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaAttemptFailure {
    /// A stable code, one of [`failure_codes`].
    pub code: &'static str,
    /// Whether the client may retry the same send with `retry_of`.
    pub retry_allowed: bool,
}

impl MediaAttemptFailure {
    pub const fn retryable(code: &'static str) -> Self {
        Self {
            code,
            retry_allowed: true,
        }
    }

    pub const fn permanent(code: &'static str) -> Self {
        Self {
            code,
            retry_allowed: false,
        }
    }
}

/// The stable error codes of a failed asynchronous send.
pub mod failure_codes {
    /// The request cannot be sent as it is.
    pub const INVALID: &str = "invalid";
    /// The account is gone or not active. Retryable when it is logged out
    /// (ADR 0143 section 2): a retry after the next login runs under the
    /// new session.
    pub const ACCOUNT_UNAVAILABLE: &str = "account_unavailable";
    /// The account's session is no longer the identity or device that
    /// accepted the send.
    pub const IDENTITY_CHANGED: &str = "identity_changed";
    /// The account's client is not connected.
    pub const NOT_CONNECTED: &str = "not_connected";
    pub const ROOM_NOT_FOUND: &str = "room_not_found";
    pub const FORBIDDEN: &str = "forbidden";
    /// The homeserver refused an upload as too large.
    pub const UPLOAD_TOO_LARGE: &str = "upload_too_large";
    /// A step with a deadline of its own ran out of time before the event
    /// request: resolving the room, a preview image's upload, or preparing
    /// the event.
    pub const TIMEOUT: &str = "timeout";
    /// The homeserver or the network failed before the event request. This
    /// includes the original's upload stalling, or its answer taking longer
    /// than `media.upstream_upload_response_timeout_secs`.
    pub const UPSTREAM_ERROR: &str = "upstream_error";
    /// The room's encryption state could not be confirmed.
    pub const ENCRYPTION_CHECK_FAILED: &str = "encryption_check_failed";
    /// Preparation would send plaintext into a room known to be encrypted.
    pub const ENCRYPTION_DOWNGRADE: &str = "encryption_downgrade";
    /// The room's encryption kept changing while the media were uploaded.
    pub const ENCRYPTION_CHANGED: &str = "encryption_changed";
    /// The account excludes insecure devices and a trust requirement
    /// refused the send (ADR 0136).
    pub const TRUST_REFUSED: &str = "trust_refused";
    /// The event is over Matrix's size limit.
    pub const EVENT_TOO_LARGE: &str = "event_too_large";
    /// The homeserver refused the event with a Matrix error.
    pub const EVENT_REJECTED: &str = "event_rejected";
    /// The homeserver rate-limited the event request.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// The homeserver rejected the session's access token, and it could not
    /// be renewed for this attempt.
    pub const UNAUTHORIZED: &str = "unauthorized";
    /// Axon could not record its own progress, so it stopped before the
    /// event request.
    pub const INTERNAL: &str = "internal";
    /// The attempt waited too long for a worker (ADR 0143 section 5).
    pub const QUEUE_TIMEOUT: &str = "queue_timeout";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_matrix_transaction_id_names_the_send_and_attempt() {
        let attempt = MediaAttempt {
            send_id: Uuid::parse_str("6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60").unwrap(),
            attempt: 2,
            user_id: "@a:x",
            device_id: "D",
            caption: "",
            formatted: None,
            relation: Relation::default(),
            previews: None,
            media: MediaSend::from(crate::message::MediaAttachment {
                kind: crate::message::MediaSendKind::File,
                filename: "f".into(),
                content_type: None,
                size_bytes: 0,
                body: crate::message::AttachmentBody::Bytes(Vec::new()),
                width: None,
                height: None,
                duration_ms: None,
                thumbnail: None,
            }),
        };
        assert_eq!(
            attempt.matrix_transaction_id(),
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-2"
        );
    }

    #[test]
    fn a_transaction_id_parses_back_to_its_send_and_attempt() {
        let send_id = Uuid::parse_str("6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60").unwrap();
        for attempt in [1, 2, 17, i32::MAX] {
            assert_eq!(
                parse_matrix_transaction_id(&matrix_transaction_id(send_id, attempt)),
                Some((send_id, attempt))
            );
        }
    }

    #[test]
    fn only_the_exact_spelling_parses() {
        for other in [
            "",
            "m1234.5",
            "axon-media-async-",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-0",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60--1",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-+2",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-02",
            "axon-media-async-6F0C5D8E-3B8A-4F3E-9A51-0D7C1B2E4F60-2",
            "axon-media-async-6f0c5d8e3b8a4f3e9a510d7c1b2e4f60-2",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-2 ",
            "x-axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-2",
            "axon-media-async-6f0c5d8e-3b8a-4f3e-9a51-0d7c1b2e4f60-99999999999",
        ] {
            assert_eq!(parse_matrix_transaction_id(other), None, "{other:?}");
        }
    }
}
