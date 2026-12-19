//! One asynchronous media-send attempt against the loopback homeserver of
//! the SDK dispatch-boundary spike (ADR 0143 sections 2 and 4).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axon_core::media_attempt::{
    failure_codes as code, LedgerError, LedgerFuture, MediaAttempt, MediaAttemptFailure,
    MediaSendLedger,
};
use axon_core::{AttachmentBody, MediaAttachment, MediaSend, MediaSendKind};
use axum::http::StatusCode;
use matrix_sdk::Room;
use serde_json::json;
use uuid::Uuid;

use super::{check_encryption, run, AttemptContext, EncryptionCheck, Ended};
use crate::dispatch_boundary_spike::{
    initial_state, joined_room_sync, room, synced_client, Homeserver, PutReply, UploadReply,
};
use crate::gateway::MediaSendBounds;
use crate::media_upload::OriginalUploads;
use crate::upload_limits::UploadRefusals;

const BOUNDS: MediaSendBounds = MediaSendBounds {
    upload: Duration::from_secs(5),
    thumbnail: Duration::from_secs(2),
    event: Duration::from_secs(2),
};
const DEVICE: &str = "SENDERDEV";
const PDF: &str = "application/pdf";
const CIPHERTEXT: &str = "application/octet-stream";

/// A ledger that writes its steps into the homeserver's log, so their order
/// against the requests can be asserted.
#[derive(Debug)]
struct Ledger {
    homeserver: Arc<Homeserver>,
    fail_mark: AtomicBool,
    /// Refuse the marker as the store does once the session has ended.
    session_ended: AtomicBool,
    blocked: AtomicBool,
    /// Block new event requests as the marker is written, as a logout that
    /// starts while the first transmission is in flight does.
    block_after_mark: AtomicBool,
}

impl Ledger {
    fn new(homeserver: &Arc<Homeserver>) -> Arc<Self> {
        Arc::new(Self {
            homeserver: Arc::clone(homeserver),
            fail_mark: AtomicBool::new(false),
            session_ended: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            block_after_mark: AtomicBool::new(false),
        })
    }
}

impl MediaSendLedger for Ledger {
    fn uploaded(&self) -> LedgerFuture<'_> {
        self.homeserver.record("LEDGER uploaded".into());
        Box::pin(async { Ok(()) })
    }

    fn mark_dispatched(&self) -> LedgerFuture<'_> {
        let failed = self.fail_mark.load(Ordering::SeqCst);
        let session_ended = self.session_ended.load(Ordering::SeqCst);
        self.homeserver
            .record(format!("LEDGER marked failed={failed}"));
        if self.block_after_mark.load(Ordering::SeqCst) {
            self.blocked.store(true, Ordering::SeqCst);
        }
        Box::pin(async move {
            if session_ended {
                Err(LedgerError::SESSION_ENDED)
            } else if failed {
                Err(LedgerError { kind: "test" })
            } else {
                Ok(())
            }
        })
    }

    fn event_requests_blocked(&self) -> bool {
        self.blocked.load(Ordering::SeqCst)
    }
}

fn attempt(send_id: Uuid, device_id: &'static str) -> MediaAttempt<'static> {
    MediaAttempt {
        send_id,
        attempt: 1,
        user_id: crate::dispatch_boundary_spike::USER,
        device_id,
        caption: "",
        formatted: None,
        relation: axon_core::Relation::default(),
        previews: None,
        media: MediaSend::from(MediaAttachment {
            kind: MediaSendKind::File,
            filename: "report.pdf".into(),
            content_type: Some(PDF.into()),
            size_bytes: 3 * 64 * 1024,
            body: AttachmentBody::Bytes(vec![7; 3 * 64 * 1024]),
            width: None,
            height: None,
            duration_ms: None,
            thumbnail: None,
        }),
    }
}

/// A homeserver, a client synced into its room, and a ledger.
async fn setup(encrypted: bool) -> (Arc<Homeserver>, Room, Arc<Ledger>) {
    let homeserver = Arc::new(Homeserver::default());
    let client = synced_client(
        &homeserver,
        vec![joined_room_sync("s1", initial_state(encrypted))],
    )
    .await;
    if encrypted {
        *homeserver.encryption_state.lock().unwrap() = Some(megolm());
    }
    let ledger = Ledger::new(&homeserver);
    (homeserver, room(&client), ledger)
}

fn megolm() -> serde_json::Value {
    json!({ "algorithm": "m.megolm.v1.aes-sha2" })
}

fn uploads(response: Duration) -> OriginalUploads {
    OriginalUploads::with_limits(2, Duration::from_secs(5), response).unwrap()
}

async fn run_attempt(
    room: &Room,
    ledger: &Arc<Ledger>,
    attempt: MediaAttempt<'_>,
    originals: &OriginalUploads,
) -> Result<String, Ended> {
    let refusals = UploadRefusals::default();
    let ctx = AttemptContext {
        room,
        account_id: Uuid::nil(),
        originals,
        refusals: &refusals,
        bounds: BOUNDS,
        ledger: ledger.clone(),
    };
    run(&ctx, attempt)
        .await
        .map(|sent| sent.response.event_id.to_string())
}

fn upload_types(homeserver: &Homeserver) -> Vec<String> {
    homeserver
        .uploads
        .lock()
        .unwrap()
        .iter()
        .map(|(content_type, _)| content_type.clone())
        .collect()
}

fn position(homeserver: &Homeserver, needle: &str) -> usize {
    homeserver
        .log()
        .iter()
        .position(|line| line.starts_with(needle))
        .unwrap_or_else(|| panic!("{needle} not in {:#?}", homeserver.log()))
}

/// The plaintext path: upload, record it, commit the marker, then exactly
/// one room-event `PUT` under the attempt's own Matrix transaction ID.
#[tokio::test]
async fn a_plain_attempt_uploads_then_marks_then_sends_once() {
    let (homeserver, room, ledger) = setup(false).await;
    let send_id = Uuid::new_v4();
    let attempt = attempt(send_id, DEVICE);
    let txn = attempt.matrix_transaction_id();

    let sent = run_attempt(&room, &ledger, attempt, &uploads(Duration::from_secs(5))).await;

    assert_eq!(sent, Ok(format!("$ev-{txn}")));
    assert_eq!(upload_types(&homeserver), [PDF]);
    assert_eq!(homeserver.uploads.lock().unwrap()[0].1, 3 * 64 * 1024);
    let puts = homeserver.event_puts();
    assert_eq!(puts.len(), 1, "{:#?}", homeserver.log());
    assert!(
        puts[0].contains(&format!("/send/m.room.message/{txn} ")),
        "{puts:?}"
    );
    let uploaded = position(&homeserver, "LEDGER uploaded");
    let marked = position(&homeserver, "LEDGER marked");
    let put = position(&homeserver, "PUT ");
    assert!(position(&homeserver, "POST /_matrix/media/v3/upload") < uploaded);
    assert!(uploaded < marked && marked < put, "{:#?}", homeserver.log());
}

/// An encrypted room gets a ciphertext original and an encrypted event.
#[tokio::test]
async fn an_encrypted_room_gets_ciphertext_and_an_encrypted_event() {
    let (homeserver, room, ledger) = setup(true).await;
    let attempt = attempt(Uuid::new_v4(), DEVICE);

    let sent = run_attempt(&room, &ledger, attempt, &uploads(Duration::from_secs(5))).await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(upload_types(&homeserver), [CIPHERTEXT]);
    let puts = homeserver.event_puts();
    assert_eq!(puts.len(), 1);
    assert!(puts[0].contains("/send/m.room.encrypted/"), "{puts:?}");
}

/// ADR 0143 section 4: encryption enabled while a plaintext upload runs. The
/// fresh lookup after the upload sees it, so the original is uploaded again
/// as ciphertext and the one event dispatched is encrypted.
#[tokio::test]
async fn encryption_enabled_mid_upload_reuploads_as_ciphertext() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.encrypt_on_upload.lock().unwrap() = Some(megolm());
    let attempt = attempt(Uuid::new_v4(), DEVICE);

    let sent = run_attempt(&room, &ledger, attempt, &uploads(Duration::from_secs(5))).await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(upload_types(&homeserver), [PDF, CIPHERTEXT]);
    let puts = homeserver.event_puts();
    assert_eq!(puts.len(), 1, "{:#?}", homeserver.log());
    assert!(puts[0].contains("/send/m.room.encrypted/"), "{puts:?}");
    let marks = homeserver
        .log()
        .iter()
        .filter(|line| line.starts_with("LEDGER marked"))
        .count();
    assert_eq!(marks, 1, "the marker comes after the ciphertext upload");
    let last_upload = homeserver
        .log()
        .iter()
        .rposition(|line| line.contains("/media/v3/upload"))
        .unwrap();
    assert!(
        position(&homeserver, "LEDGER uploaded") > last_upload,
        "the send reads as uploading through the re-upload: {:#?}",
        homeserver.log()
    );
    assert!(
        position(&homeserver, "LEDGER marked")
            > homeserver
                .log()
                .iter()
                .rposition(|line| line.contains("/media/v3/upload"))
                .unwrap()
    );
}

/// A stale cached `NotEncrypted` for a room the homeserver reports as
/// encrypted: the fresh lookup forces a ciphertext upload from the start.
#[tokio::test]
async fn a_stale_plaintext_cache_still_uploads_ciphertext() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.encryption_state.lock().unwrap() = Some(megolm());
    let attempt = attempt(Uuid::new_v4(), DEVICE);

    let sent = run_attempt(&room, &ledger, attempt, &uploads(Duration::from_secs(5))).await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(upload_types(&homeserver), [CIPHERTEXT]);
    assert!(homeserver.event_puts()[0].contains("/send/m.room.encrypted/"));
}

/// A failed encryption lookup is a definite, retryable failure before any
/// upload or event.
#[tokio::test]
async fn a_failed_encryption_lookup_fails_before_anything_is_sent() {
    let (homeserver, room, ledger) = setup(false).await;
    homeserver
        .fail_encryption_lookup
        .store(true, Ordering::SeqCst);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::ENCRYPTION_CHECK_FAILED
        )))
    );
    assert!(homeserver.uploads.lock().unwrap().is_empty());
    assert!(homeserver.event_puts().is_empty());
}

/// A marker that cannot be written keeps the event off the wire, and the
/// failure is retryable.
#[tokio::test]
async fn a_failed_marker_write_keeps_the_event_off_the_wire() {
    let (homeserver, room, ledger) = setup(true).await;
    ledger.fail_mark.store(true, Ordering::SeqCst);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::INTERNAL
        )))
    );
    assert!(
        homeserver.event_puts().is_empty(),
        "{:#?}",
        homeserver.log()
    );
}

/// A homeserver that stores the event and answers too late: an unknown
/// outcome, with exactly one `PUT`.
#[tokio::test]
async fn a_lost_response_is_an_unknown_outcome_after_one_put() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.puts.lock().unwrap() = VecDeque::from([PutReply::StoreThenStall]);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(sent, Err(Ended::Unknown));
    assert_eq!(homeserver.event_puts().len(), 1);
    assert_eq!(homeserver.stored.lock().unwrap().len(), 1);
}

/// Each answer to the event request, classified: only a Matrix error that
/// is not a timeout proves the event was refused.
#[tokio::test]
async fn event_answers_are_classified_by_what_they_prove() {
    let cases = [
        (PutReply::BadGateway, Ended::Unknown),
        (
            PutReply::Forbidden,
            Ended::Failed(MediaAttemptFailure::permanent(code::FORBIDDEN)),
        ),
        (
            PutReply::StoreThenClientError(StatusCode::REQUEST_TIMEOUT, Some("M_UNKNOWN")),
            Ended::Unknown,
        ),
        (
            PutReply::StoreThenClientError(StatusCode::NOT_FOUND, None),
            Ended::Unknown,
        ),
        (
            PutReply::StoreThenClientError(StatusCode::BAD_REQUEST, Some("M_BAD_JSON")),
            Ended::Failed(MediaAttemptFailure::permanent(code::EVENT_REJECTED)),
        ),
    ];
    for (reply, expected) in cases {
        let (homeserver, room, ledger) = setup(false).await;
        *homeserver.puts.lock().unwrap() = VecDeque::from([reply]);
        let sent = run_attempt(
            &room,
            &ledger,
            attempt(Uuid::new_v4(), DEVICE),
            &uploads(Duration::from_secs(5)),
        )
        .await;
        assert_eq!(sent, Err(expected), "{reply:?}");
        assert_eq!(homeserver.event_puts().len(), 1, "{reply:?}");
    }
}

/// `M_UNKNOWN_TOKEN` is an explicit rejection: the SDK refreshes the token
/// and the guard allows the resend, under the same transaction ID and the
/// marker already written. If new event requests are blocked after the
/// first transmission, the resend is refused, and the rejection proves
/// nothing was stored.
#[tokio::test]
async fn an_auth_resend_follows_only_an_explicit_rejection() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.puts.lock().unwrap() = VecDeque::from([PutReply::UnknownToken]);
    let send_id = Uuid::new_v4();
    let txn = attempt(send_id, DEVICE).matrix_transaction_id();

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(send_id, DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(sent, Ok(format!("$ev-{txn}")));
    let puts = homeserver.event_puts();
    assert_eq!(puts.len(), 2, "{:#?}", homeserver.log());
    assert!(puts.iter().all(|put| put.contains(&txn)));
    assert!(puts[1].ends_with("token=token-2"), "{puts:?}");
    let marks = homeserver
        .log()
        .iter()
        .filter(|line| line.starts_with("LEDGER marked"))
        .count();
    assert_eq!(marks, 1);

    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.puts.lock().unwrap() = VecDeque::from([PutReply::UnknownToken]);
    ledger.block_after_mark.store(true, Ordering::SeqCst);
    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;
    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::UNAUTHORIZED
        )))
    );
    assert_eq!(homeserver.event_puts().len(), 1);
}

/// Logout blocks new event requests (ADR 0143 section 2): with them
/// blocked, the first transmission is refused before any marker, so nothing
/// was sent and the failure is definite. It reads as the account being
/// unavailable, as when logout's stop cancels the attempt.
#[tokio::test]
async fn a_blocked_attempt_writes_no_marker_and_sends_nothing() {
    let (homeserver, room, ledger) = setup(false).await;
    ledger.blocked.store(true, Ordering::SeqCst);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::ACCOUNT_UNAVAILABLE
        )))
    );
    assert!(
        homeserver.event_puts().is_empty(),
        "{:#?}",
        homeserver.log()
    );
    assert!(
        !homeserver
            .log()
            .iter()
            .any(|line| line.starts_with("LEDGER marked")),
        "{:#?}",
        homeserver.log()
    );
}

/// Review finding (#1552): logout's state change can land before its stop
/// blocks the account, and the store then refuses the marker. Nothing was
/// sent, so that reads as the account being unavailable too, not as an
/// internal failure.
#[tokio::test]
async fn a_marker_refused_because_the_session_ended_fails_as_account_unavailable() {
    let (homeserver, room, ledger) = setup(false).await;
    ledger.session_ended.store(true, Ordering::SeqCst);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::ACCOUNT_UNAVAILABLE
        )))
    );
    assert!(
        homeserver.event_puts().is_empty(),
        "{:#?}",
        homeserver.log()
    );
}

/// ADR 0143 section 5: the homeserver slow to answer the original's upload
/// is a retryable failure, with no room-event request at all. The uploader
/// reports its stall and response deadlines as the homeserver failing.
#[tokio::test]
async fn an_upload_response_timeout_is_retryable_and_sends_no_event() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.upload_replies.lock().unwrap() =
        VecDeque::from([UploadReply::Delay(Duration::from_secs(3))]);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_millis(300)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::retryable(
            code::UPSTREAM_ERROR
        )))
    );
    assert!(homeserver.event_puts().is_empty());
    assert!(!homeserver
        .log()
        .iter()
        .any(|line| line.starts_with("LEDGER")));
}

/// An upload refused as too large cannot succeed by retrying.
#[tokio::test]
async fn an_upload_refused_as_too_large_is_permanent() {
    let (homeserver, room, ledger) = setup(false).await;
    *homeserver.upload_replies.lock().unwrap() = VecDeque::from([UploadReply::TooLarge]);

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), DEVICE),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::permanent(
            code::UPLOAD_TOO_LARGE
        )))
    );
    assert!(homeserver.event_puts().is_empty());
}

/// An attempt accepted under another device never runs under this one.
#[tokio::test]
async fn an_attempt_runs_only_under_the_device_that_accepted_it() {
    let (homeserver, room, ledger) = setup(false).await;

    let sent = run_attempt(
        &room,
        &ledger,
        attempt(Uuid::new_v4(), "OTHERDEVICE"),
        &uploads(Duration::from_secs(5)),
    )
    .await;

    assert_eq!(
        sent,
        Err(Ended::Failed(MediaAttemptFailure::permanent(
            code::IDENTITY_CHANGED
        )))
    );
    assert!(homeserver.uploads.lock().unwrap().is_empty());
    assert!(homeserver.event_puts().is_empty());
}

/// ADR 0143 section 4, step 3, for every combination: plaintext preparation
/// in a room known to be encrypted is a downgrade, whatever the media; an
/// encrypted event over plaintext media is a mismatch to re-upload.
#[test]
fn the_encryption_check_never_downgrades() {
    use EncryptionCheck::{Downgrade, Mismatch};
    for (media, known, prepared, expected) in [
        (false, false, false, Ok(())),
        (false, false, true, Err(Mismatch)),
        (false, true, false, Err(Downgrade)),
        (false, true, true, Err(Mismatch)),
        (true, true, false, Err(Downgrade)),
        (true, true, true, Ok(())),
        (true, false, false, Err(Downgrade)),
        (true, false, true, Ok(())),
    ] {
        assert_eq!(
            check_encryption(media, known, prepared),
            expected,
            "media {media} known {known} prepared {prepared}"
        );
    }
}

/// A guard that ever allowed an SDK retry cannot prove a later rejection.
#[test]
fn a_rejection_after_an_allowed_retry_is_unknown() {
    let error = matrix_sdk::Error::Http(Box::new(matrix_sdk::HttpError::TransmitRefused {
        reason: matrix_sdk::transmit_guard::TransmitReason::AuthResend,
        source: "logout".into(),
    }));
    assert_eq!(
        super::classify(&error, true, false),
        Ended::Failed(MediaAttemptFailure::retryable(code::UNAUTHORIZED))
    );
    assert_eq!(super::classify(&error, true, true), Ended::Unknown);
    assert_eq!(
        super::classify(&error, false, false),
        Ended::Failed(MediaAttemptFailure::retryable(code::INTERNAL)),
        "refused before any transmission"
    );
}
