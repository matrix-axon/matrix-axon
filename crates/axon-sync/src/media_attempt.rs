//! One attempt of an asynchronous media send, up to and including the
//! dispatch boundary (ADR 0143 sections 2 and 4; issue 1463).
//!
//! The attempt does what the synchronous send does, with the same validation,
//! the streamed original uploader and the same event builder, and adds three
//! things:
//!
//! 1. It runs only under the Matrix identity and device that accepted it.
//! 2. Before the event is dispatched it checks the room's encryption against
//!    the media and the prepared event, in the order of ADR 0143 section 4.
//!    Plaintext media in a room that turns out to be encrypted are uploaded
//!    again as ciphertext. Preparation that would send plaintext into a room
//!    known to be encrypted fails before dispatch.
//! 3. The prepared event is sent behind a [`TransmitGuard`] that commits the
//!    durable dispatch marker before the room-event request reaches the
//!    transport, under a Matrix transaction ID of its own and with the SDK's
//!    retries disabled. The guard refuses every retry, and allows an auth
//!    resend only after an explicit `M_UNKNOWN_TOKEN`, so the outcome of the
//!    attempt can be classified: `sent`, `failed` only on proof that nothing
//!    was stored, and otherwise `outcome_unknown`.
//!
//! The original's upload has no wall-clock bound, only the uploader's stall
//! and response bounds. Every other step keeps a bound of its own
//! ([`MediaSendBounds`]).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axon_core::link_preview::{self, LinkPreview, PreviewImage};
use axon_core::media_attempt::{
    failure_codes as code, LedgerError, MediaAttempt, MediaAttemptFailure, MediaSendLedger,
};
use axon_core::{AttachmentBody, MediaAttachment, MediaSend, MediaSendKind, MediaThumbnail};
use futures_util::{FutureExt, StreamExt, TryStreamExt};
use matrix_sdk::config::RequestConfig;
use matrix_sdk::room::futures::{PreparedRawMessageLikeEvent, SendMessageLikeEventResult};
use matrix_sdk::ruma::api::error::ErrorKind;
use matrix_sdk::ruma::events::room::message::{RoomMessageEventContent, TextMessageEventContent};
use matrix_sdk::ruma::events::room::{MediaSource, ThumbnailInfo};
use matrix_sdk::ruma::exports::http::{Method, StatusCode};
use matrix_sdk::ruma::OwnedTransactionId;
use matrix_sdk::transmit_guard::{
    SharedTransmitGuard, TransmitAttempt, TransmitGuard, TransmitGuardError, TransmitReason,
};
use matrix_sdk::{BoxFuture, HttpError, Room};
use serde_json::Value;
use uuid::Uuid;

use crate::error::GatewayError;
use crate::gateway::{
    attachment_info, attachment_reply, check_preview_content, effective_mime, ensure_joined,
    fresh_room_encryption, media_content_with_relation, media_message_type, message_relates_to,
    preview_entry, thread_member_root, trust_refusal, upload_thumbnail,
    validate_preview_media_source, MediaSendBounds,
};
use crate::media_upload::{Original, OriginalUploads};
use crate::upload_limits::UploadRefusals;

/// A backstop for image inspection, which has a budget of its own (ADR 0142
/// section 5). The original's upload has no wall-clock bound to cut it at.
const INSPECTION_BACKSTOP: Duration = Duration::from_secs(10);

/// Everything an attempt runs against.
pub(crate) struct AttemptContext<'a> {
    pub room: &'a Room,
    pub account_id: Uuid,
    pub originals: &'a OriginalUploads,
    pub refusals: &'a UploadRefusals,
    /// `upload` bounds the encryption lookups and each preview image's
    /// upload; `thumbnail` the thumbnail's; `event` preparation and the
    /// event request.
    pub bounds: MediaSendBounds,
    pub ledger: Arc<dyn MediaSendLedger>,
}

/// How an attempt ended, short of success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    Failed(MediaAttemptFailure),
    Unknown,
}

impl From<MediaAttemptFailure> for Ended {
    fn from(failure: MediaAttemptFailure) -> Self {
        Self::Failed(failure)
    }
}

/// Run one attempt in `ctx.room`.
pub(crate) async fn run(
    ctx: &AttemptContext<'_>,
    attempt: MediaAttempt<'_>,
) -> Result<SendMessageLikeEventResult, Ended> {
    let room = ctx.room;
    let log = Log {
        account_id: ctx.account_id,
        room_id: room.room_id().as_str(),
        send_id: attempt.send_id,
        attempt: attempt.attempt,
    };
    check_identity(room, attempt.user_id, attempt.device_id).inspect_err(|_| {
        tracing::warn!(
            account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
            attempt = log.attempt, "async media send: the account's session is not the one that accepted it"
        );
    })?;
    let txn_id = OwnedTransactionId::from(attempt.matrix_transaction_id());
    let MediaAttempt {
        caption,
        formatted,
        relation,
        previews,
        media: MediaSend {
            mut attachment,
            image,
        },
        ..
    } = attempt;

    // Everything the request can get wrong, before any upload.
    if let Some(previews) = &previews {
        link_preview::preflight(
            caption,
            formatted,
            relation,
            &previews
                .iter()
                .map(|p| (p.metadata.clone(), p.image.is_some()))
                .collect::<Vec<_>>(),
            true,
        )
        .map_err(|_| MediaAttemptFailure::permanent(code::INVALID))?;
    }
    message_relates_to(relation).map_err(failure)?;
    attachment_reply(relation).map_err(failure)?;
    thread_member_root(relation).map_err(failure)?;
    let mime =
        effective_mime(attachment.kind, attachment.content_type.as_deref()).map_err(failure)?;
    attachment_info(&attachment).map_err(failure)?;
    ensure_joined(room).map_err(failure)?;

    let mut encrypted = bounded(
        ctx.bounds.upload,
        fresh_room_encryption(room, ctx.account_id),
    )
    .await
    .map_err(|_| MediaAttemptFailure::retryable(code::ENCRYPTION_CHECK_FAILED))?;

    // The original is streamed from its staging file. The attachment keeps
    // its metadata, and the thumbnail and preview images their bytes, so a
    // ciphertext upload can read them all again.
    let body = std::mem::replace(&mut attachment.body, AttachmentBody::Bytes(Vec::new()));
    let original = Original::new(body, attachment.size_bytes);
    let started = std::time::Instant::now();
    let client = room.client();
    let upload = ctx.originals.upload(
        &client,
        &original,
        &mime,
        &attachment.filename,
        encrypted,
        ctx.refusals,
    );
    let source = match image {
        Some(image) => {
            let inspect = async {
                Ok(tokio::time::timeout(INSPECTION_BACKSTOP, image)
                    .await
                    .unwrap_or_else(|_| {
                        tracing::warn!(
                            account_id = %log.account_id, room_id = log.room_id,
                            send_id = %log.send_id, error_kind = "inspection_backstop",
                            "image inspection outlasted its backstop; sending without its metadata"
                        );
                        axon_core::SendImageMetadata::default()
                    }))
            };
            let (metadata, source) = tokio::try_join!(inspect, upload).map_err(failure)?;
            metadata.apply(&mut attachment);
            source
        }
        None => upload.await.map_err(failure)?,
    };
    // Inspection can add dimensions: check what the event will carry.
    attachment_info(&attachment).map_err(failure)?;
    let mut uploaded = Uploaded {
        encrypted,
        original: Some(source),
        thumbnail: None,
        previews: None,
    };
    uploaded
        .extras(ctx, &attachment, previews.as_deref())
        .await?;
    tracing::info!(
        account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
        attempt = log.attempt, size_bytes = attachment.size_bytes, encrypted,
        thumbnail = uploaded.thumbnail.is_some(), elapsed_ms = started.elapsed().as_millis(),
        "async media send: media uploaded"
    );
    let caption = (!caption.is_empty()).then(|| match formatted {
        Some(f) => TextMessageEventContent::html(caption, f.body),
        None => TextMessageEventContent::plain(caption),
    });
    // At most one ciphertext upload after the first pass: once the media
    // are ciphertext, the encryption checks either pass or fail for good.
    loop {
        let content = bounded(ctx.bounds.event, async {
            let message = RoomMessageEventContent::new(media_message_type(
                attachment.kind,
                attachment.filename.clone(),
                &mime,
                uploaded
                    .original
                    .take()
                    .expect("one content per upload pass"),
                attachment_info(&attachment)?,
                caption.clone(),
                uploaded.thumbnail.take(),
            ));
            let content = media_content_with_relation(room, message, relation).await?;
            let mut content = serde_json::to_value(content)
                .map_err(|_| GatewayError::Invalid("invalid media metadata".into()))?;
            if let Some(entries) = uploaded.previews.take() {
                link_preview::install_previews(&mut content, entries);
                check_preview_content(room.room_id(), &mut content)?;
            }
            Ok(content)
        })
        .await
        .map_err(failure)?;

        // ADR 0143 section 4, step 1: ciphertext media are evidence enough;
        // plaintext media need the homeserver's word, which is persisted
        // where preparation reads it.
        let known_encrypted = encrypted
            || bounded(
                ctx.bounds.upload,
                fresh_room_encryption(room, ctx.account_id),
            )
            .await
            .map_err(|_| MediaAttemptFailure::retryable(code::ENCRYPTION_CHECK_FAILED))?;
        let prepared = if known_encrypted && !encrypted {
            None
        } else {
            // Step 2: prepare, and read the decision preparation took.
            let prepared = bounded_sdk(
                ctx.bounds.event,
                room.send_raw("m.room.message", content)
                    .with_transaction_id(&txn_id)
                    .with_request_config(event_request_config(ctx.bounds.event))
                    .prepare(),
            )
            .await
            .map_err(|error| prepare_failure(&log, error))?;
            // Step 3.
            match check_encryption(encrypted, known_encrypted, prepared.is_encrypted()) {
                Ok(()) => Some(prepared),
                Err(EncryptionCheck::Downgrade) => {
                    tracing::error!(
                        account_id = %log.account_id, room_id = log.room_id,
                        send_id = %log.send_id, attempt = log.attempt,
                        "async media send: preparation chose plaintext in a room known to be encrypted; not sending"
                    );
                    return Err(MediaAttemptFailure::permanent(code::ENCRYPTION_DOWNGRADE).into());
                }
                Err(EncryptionCheck::Mismatch) => None,
            }
        };
        if let Some(prepared) = prepared {
            // The media this event refers to are all uploaded: only now does
            // the send move on to `sending`, so a ciphertext re-upload above
            // still reads as `uploading`. The marker needs `sending`.
            ctx.ledger.uploaded().await.map_err(|error| {
                tracing::warn!(
                    account_id = %log.account_id, send_id = %log.send_id, error_kind = error.kind,
                    "async media send: could not record the upload; stopping before the event"
                );
                MediaAttemptFailure::retryable(code::INTERNAL)
            })?;
            // Step 4.
            return dispatch(ctx, &log, prepared).await;
        }
        if encrypted {
            // Unreachable: ciphertext media never mismatch an encrypted
            // event, and plaintext preparation is a downgrade.
            return Err(MediaAttemptFailure::retryable(code::ENCRYPTION_CHANGED).into());
        }
        tracing::info!(
            account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
            attempt = log.attempt,
            "async media send: the room became encrypted during a plain upload; uploading again as ciphertext"
        );
        encrypted = true;
        let source = ctx
            .originals
            .upload(
                &client,
                &original,
                &mime,
                &attachment.filename,
                true,
                ctx.refusals,
            )
            .await
            .map_err(failure)?;
        uploaded = Uploaded {
            encrypted: true,
            original: Some(source),
            thumbnail: None,
            previews: None,
        };
        uploaded
            .extras(ctx, &attachment, previews.as_deref())
            .await?;
    }
}

/// What one upload pass produced, taken apart as the event is built.
struct Uploaded {
    encrypted: bool,
    original: Option<MediaSource>,
    thumbnail: Option<(MediaSource, Box<ThumbnailInfo>)>,
    previews: Option<Vec<Value>>,
}

impl Uploaded {
    /// Upload the thumbnail (best-effort, as ADR 0142 section 6 has it) and
    /// the preview images, encrypted when the original was.
    async fn extras(
        &mut self,
        ctx: &AttemptContext<'_>,
        attachment: &MediaAttachment,
        previews: Option<&[LinkPreview]>,
    ) -> Result<(), Ended> {
        let room = ctx.room;
        if let Some(thumbnail) = attachment
            .thumbnail
            .as_ref()
            .filter(|_| attachment.kind != MediaSendKind::Audio)
        {
            self.thumbnail = upload_thumbnail(
                room,
                MediaThumbnail::clone(thumbnail),
                self.encrypted,
                ctx.bounds.thumbnail,
                ctx.refusals,
            )
            .await
            .filter(|(source, _)| validate_preview_media_source(source).is_ok());
        }
        if let Some(previews) = previews {
            let encrypted = self.encrypted;
            let entries = bounded(
                ctx.bounds.upload,
                futures_util::stream::iter(previews.iter().map(clone_preview))
                    .map(|preview| preview_entry(room, preview, encrypted, ctx.refusals).boxed())
                    .buffered(2)
                    .try_collect::<Vec<_>>(),
            )
            .await
            .map_err(failure)?;
            self.previews = Some(entries);
        }
        Ok(())
    }
}

fn clone_preview(preview: &LinkPreview) -> LinkPreview {
    LinkPreview {
        metadata: preview.metadata.clone(),
        image: preview.image.as_ref().map(|image| PreviewImage {
            bytes: image.bytes.clone(),
            mimetype: image.mimetype.clone(),
            width: image.width,
            height: image.height,
        }),
    }
}

/// Send the prepared event behind the dispatch guard and classify what
/// happened.
async fn dispatch(
    ctx: &AttemptContext<'_>,
    log: &Log<'_>,
    prepared: PreparedRawMessageLikeEvent<'_>,
) -> Result<SendMessageLikeEventResult, Ended> {
    let encrypted = prepared.is_encrypted();
    let guard = Arc::new(DispatchGuard::new(ctx.ledger.clone()));
    let started = std::time::Instant::now();
    // The request has its own timeout (`event_request_config`) and the
    // marker write its database deadlines. This bound is a backstop: after
    // the marker, running into it is an unknown outcome like any other.
    let backstop = ctx.bounds.event.saturating_mul(2) + Duration::from_secs(30);
    let shared: SharedTransmitGuard = guard.clone();
    let result = tokio::time::timeout(backstop, prepared.with_transmit_guard(shared)).await;
    let marked = guard.marked();
    let outcome = match result {
        Ok(Ok(sent)) => {
            tracing::info!(
                account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                attempt = log.attempt, event_id = %sent.response.event_id, encrypted,
                elapsed_ms = started.elapsed().as_millis(), "async media send: event sent"
            );
            return Ok(sent);
        }
        Ok(Err(error)) => {
            let ended = if !marked && guard.refused_at_logout() {
                // Logout refused the first transmission: nothing was sent,
                // as when its stop cancels the attempt (ADR 0143 section 2).
                MediaAttemptFailure::retryable(code::ACCOUNT_UNAVAILABLE).into()
            } else {
                classify(&error, marked, guard.retry_allowed())
            };
            let status = error
                .as_client_api_error()
                .map(|api| api.status_code.as_u16());
            let errcode = error.client_api_error_kind().map(|kind| kind.errcode());
            tracing::warn!(
                account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                attempt = log.attempt, marked, status, ?errcode, outcome = ?ended,
                elapsed_ms = started.elapsed().as_millis(), "async media send: event request failed"
            );
            ended
        }
        Err(_) => {
            tracing::warn!(
                account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                attempt = log.attempt, marked, backstop_secs = backstop.as_secs(),
                "async media send: the event request outlasted its backstop"
            );
            if marked {
                Ended::Unknown
            } else {
                MediaAttemptFailure::retryable(code::TIMEOUT).into()
            }
        }
    };
    Err(outcome)
}

/// ADR 0143 section 2's classification of a failed event send.
///
/// `marked` is whether the guard committed the dispatch marker, which it
/// does before the first transmission; `retry_allowed` whether it let any
/// SDK retry through, after which an earlier transmission of unknown outcome
/// can precede whatever error came last.
pub(crate) fn classify(error: &matrix_sdk::Error, marked: bool, retry_allowed: bool) -> Ended {
    if !marked {
        // Nothing reached the transport: the guard refused the first
        // transmission because the marker could not be written, or the send
        // failed before it.
        return match error {
            matrix_sdk::Error::Http(http)
                if matches!(**http, HttpError::TransmitRefused { .. }) =>
            {
                MediaAttemptFailure::retryable(code::INTERNAL).into()
            }
            _ => sdk_failure(error).into(),
        };
    }
    if retry_allowed {
        return Ended::Unknown;
    }
    let matrix_sdk::Error::Http(http) = error else {
        return Ended::Unknown;
    };
    match &**http {
        // The resend follows an explicit `M_UNKNOWN_TOKEN` rejection of the
        // only transmission: the homeserver did not act on it.
        HttpError::TransmitRefused {
            reason: TransmitReason::AuthResend,
            ..
        }
        | HttpError::RefreshToken(_) => {
            return MediaAttemptFailure::retryable(code::UNAUTHORIZED).into()
        }
        // A refused repeat of a transmission of unknown outcome.
        HttpError::TransmitRefused { .. } => return Ended::Unknown,
        _ => {}
    }
    // Only a Matrix error proves the homeserver itself refused the event. A
    // proxy's 4xx can come after it forwarded the request, and a 408 is a
    // timeout whatever its body.
    match (http.as_client_api_error(), http.client_api_error_kind()) {
        (Some(api), Some(kind))
            if api.status_code.is_client_error()
                && api.status_code != StatusCode::REQUEST_TIMEOUT =>
        {
            let failure = match kind {
                ErrorKind::LimitExceeded(_) => MediaAttemptFailure::retryable(code::RATE_LIMITED),
                ErrorKind::UnknownToken(_) => MediaAttemptFailure::retryable(code::UNAUTHORIZED),
                ErrorKind::Forbidden => MediaAttemptFailure::permanent(code::FORBIDDEN),
                ErrorKind::TooLarge => MediaAttemptFailure::permanent(code::EVENT_TOO_LARGE),
                _ => MediaAttemptFailure::permanent(code::EVENT_REJECTED),
            };
            failure.into()
        }
        _ => Ended::Unknown,
    }
}

/// Why the prepared event, the media and the evidence disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncryptionCheck {
    /// The room is encrypted and the media are plaintext: upload them again
    /// as ciphertext before any marker.
    Mismatch,
    /// Preparation chose plaintext for a room known to be encrypted.
    Downgrade,
}

/// ADR 0143 section 4, step 3. The room is known to be encrypted if the SDK
/// had observed it, the fresh lookup reported it, or the media are
/// ciphertext; encryption is never disabled, so plaintext preparation after
/// any of that is a downgrade. Otherwise the event and the media must agree.
pub(crate) fn check_encryption(
    media_encrypted: bool,
    known_encrypted: bool,
    prepared_encrypted: bool,
) -> Result<(), EncryptionCheck> {
    if (known_encrypted || media_encrypted) && !prepared_encrypted {
        return Err(EncryptionCheck::Downgrade);
    }
    if prepared_encrypted != media_encrypted {
        return Err(EncryptionCheck::Mismatch);
    }
    Ok(())
}

/// The guard on the room-event request (ADR 0143 section 2).
///
/// The first transmission commits the dispatch marker, and nothing reaches
/// the transport if that fails or new event requests are blocked. An auth
/// resend follows an explicit rejection and may proceed under the marker,
/// unless new event requests are blocked.
/// Every retry is refused, so the rejected transmission was the only one.
#[derive(Debug)]
pub(crate) struct DispatchGuard {
    ledger: Arc<dyn MediaSendLedger>,
    marked: AtomicBool,
    /// Whether any `Retry` was allowed. Never, with this policy; kept so
    /// classification stays sound if the policy is relaxed.
    retry_allowed: AtomicBool,
    /// Whether the first transmission was refused at logout: new event
    /// requests were blocked, or the store refused the marker because the
    /// account's session had ended.
    refused_at_logout: AtomicBool,
}

impl DispatchGuard {
    pub(crate) fn new(ledger: Arc<dyn MediaSendLedger>) -> Self {
        Self {
            ledger,
            marked: AtomicBool::new(false),
            retry_allowed: AtomicBool::new(false),
            refused_at_logout: AtomicBool::new(false),
        }
    }

    pub(crate) fn marked(&self) -> bool {
        self.marked.load(Ordering::SeqCst)
    }

    pub(crate) fn retry_allowed(&self) -> bool {
        self.retry_allowed.load(Ordering::SeqCst)
    }

    pub(crate) fn refused_at_logout(&self) -> bool {
        self.refused_at_logout.load(Ordering::SeqCst)
    }

    async fn decide(&self, attempt: &TransmitAttempt) -> Result<(), TransmitGuardError> {
        if attempt.method != Method::PUT || !attempt.path.contains("/send/") {
            return Err("not a room event request".into());
        }
        match attempt.reason {
            TransmitReason::Initial if !self.marked() => {
                if self.ledger.event_requests_blocked() {
                    self.refused_at_logout.store(true, Ordering::SeqCst);
                    return Err("new event requests are blocked".into());
                }
                // Logout's state change can land before its stop blocks the
                // account: the store refuses the marker then.
                if let Err(error) = self.ledger.mark_dispatched().await {
                    if error == LedgerError::SESSION_ENDED {
                        self.refused_at_logout.store(true, Ordering::SeqCst);
                    }
                    return Err(error.into());
                }
                self.marked.store(true, Ordering::SeqCst);
                Ok(())
            }
            TransmitReason::AuthResend if self.marked() => {
                if self.ledger.event_requests_blocked() {
                    return Err("new event requests are blocked".into());
                }
                Ok(())
            }
            reason => Err(format!("refusing a {reason:?} transmission").into()),
        }
    }
}

impl TransmitGuard for DispatchGuard {
    fn before_transmit(
        &self,
        attempt: TransmitAttempt,
    ) -> BoxFuture<'_, Result<(), TransmitGuardError>> {
        Box::pin(async move {
            let decision = self.decide(&attempt).await;
            tracing::debug!(
                reason = ?attempt.reason,
                allowed = decision.is_ok(),
                "async media send: dispatch guard"
            );
            decision
        })
    }
}

/// The event request: the SDK's transient retries off, so each attempt
/// transmits once unless an auth resend follows an explicit rejection, and
/// its own timeout.
fn event_request_config(timeout: Duration) -> RequestConfig {
    RequestConfig::new().disable_retry().timeout(timeout)
}

/// The account's session must still be the identity and device that
/// accepted the attempt (ADR 0143 section 2): a replacement session uses
/// another device, under which the attempt's Matrix transaction means
/// nothing.
fn check_identity(room: &Room, user_id: &str, device_id: &str) -> Result<(), Ended> {
    let client = room.client();
    let same = client.user_id().is_some_and(|id| id.as_str() == user_id)
        && client
            .device_id()
            .is_some_and(|id| id.as_str() == device_id);
    if same {
        Ok(())
    } else {
        Err(MediaAttemptFailure::permanent(code::IDENTITY_CHANGED).into())
    }
}

/// A definite failure before the event request, from what went wrong.
pub(crate) fn failure(error: GatewayError) -> Ended {
    gateway_failure(&error).into()
}

/// The status code and retry policy for a gateway error that happened before
/// any event request.
pub(crate) fn gateway_failure(error: &GatewayError) -> MediaAttemptFailure {
    use MediaAttemptFailure as F;
    match error {
        GatewayError::Invalid(_)
        | GatewayError::PreviewsChanged
        | GatewayError::ImagePackNotFound(_)
        | GatewayError::ImagePack(_)
        | GatewayError::PushRulesChanged
        | GatewayError::NoEvents(_)
        | GatewayError::MediaNotFound(_) => F::permanent(code::INVALID),
        GatewayError::SendRejected(error) => gateway_failure(error),
        GatewayError::SendRateLimited(_) => F::retryable(code::RATE_LIMITED),
        GatewayError::EventTooLarge => F::permanent(code::EVENT_TOO_LARGE),
        GatewayError::UploadTooLarge(_) => F::permanent(code::UPLOAD_TOO_LARGE),
        GatewayError::Timeout(_) => F::retryable(code::TIMEOUT),
        GatewayError::UnknownAccount(_) => F::permanent(code::ACCOUNT_UNAVAILABLE),
        // Logged out: a retry after the next login runs under that session.
        GatewayError::AccountNotActive(_) => F::retryable(code::ACCOUNT_UNAVAILABLE),
        GatewayError::RoomNotFound(_) => F::permanent(code::ROOM_NOT_FOUND),
        GatewayError::Forbidden(_) => F::permanent(code::FORBIDDEN),
        GatewayError::NotConnected(_) => F::retryable(code::NOT_CONNECTED),
        GatewayError::TrustRefused(_) => F::retryable(code::TRUST_REFUSED),
        GatewayError::Upstream(_)
        | GatewayError::Overloaded(_)
        | GatewayError::Internal(_)
        | GatewayError::Undecryptable(_) => F::retryable(code::UPSTREAM_ERROR),
    }
}

/// An SDK error from preparation, or from a send that never transmitted:
/// [`map_sdk_err`](crate::gateway::map_sdk_err)'s reading, with a trust refusal
/// told apart.
fn sdk_failure(error: &matrix_sdk::Error) -> MediaAttemptFailure {
    if trust_refusal(error).is_some() {
        return MediaAttemptFailure::retryable(code::TRUST_REFUSED);
    }
    match error.client_api_error_kind() {
        Some(ErrorKind::Forbidden) => MediaAttemptFailure::permanent(code::FORBIDDEN),
        Some(ErrorKind::TooLarge) => MediaAttemptFailure::permanent(code::EVENT_TOO_LARGE),
        Some(ErrorKind::LimitExceeded(_)) => MediaAttemptFailure::retryable(code::RATE_LIMITED),
        _ => MediaAttemptFailure::retryable(code::UPSTREAM_ERROR),
    }
}

fn prepare_failure(log: &Log<'_>, error: SdkStep) -> Ended {
    match error {
        SdkStep::TimedOut => {
            tracing::warn!(
                account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                attempt = log.attempt, "async media send: preparing the event timed out"
            );
            MediaAttemptFailure::retryable(code::TIMEOUT).into()
        }
        SdkStep::Failed(error) => {
            let failure = sdk_failure(&error);
            if let Some(refusal) = trust_refusal(&error) {
                tracing::info!(
                    account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                    code = refusal.code(), affected_user_ids = ?refusal.user_ids(),
                    "send refused: insecure device exclusion",
                );
            } else {
                tracing::warn!(
                    account_id = %log.account_id, room_id = log.room_id, send_id = %log.send_id,
                    attempt = log.attempt, error_kind = failure.code,
                    "async media send: preparing the event failed"
                );
            }
            failure.into()
        }
    }
}

enum SdkStep {
    TimedOut,
    Failed(matrix_sdk::Error),
}

async fn bounded_sdk<T>(
    limit: Duration,
    fut: impl std::future::Future<Output = Result<T, matrix_sdk::Error>>,
) -> Result<T, SdkStep> {
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result.map_err(SdkStep::Failed),
        Err(_) => Err(SdkStep::TimedOut),
    }
}

/// `fut` under `limit`, running out as a [`GatewayError::Timeout`].
async fn bounded<T>(
    limit: Duration,
    fut: impl std::future::Future<Output = Result<T, GatewayError>>,
) -> Result<T, GatewayError> {
    tokio::time::timeout(limit, fut)
        .await
        .map_err(|_| GatewayError::Timeout(format!("timed out after {}s", limit.as_secs())))?
}

/// The fields every log line of an attempt carries.
struct Log<'a> {
    account_id: Uuid,
    room_id: &'a str,
    send_id: Uuid,
    attempt: i32,
}

#[cfg(test)]
#[path = "media_attempt_tests.rs"]
mod tests;
