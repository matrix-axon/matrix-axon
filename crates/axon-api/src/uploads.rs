//! Port for staged media uploads (M15a, ADR 0059).
//!
//! The API crate owns the capability it needs: accept a bounded stream of bytes,
//! persist normalized metadata, and later delete an unsent staged upload. The
//! concrete filesystem + store implementation is wired in by `axon-server`.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use axon_core::{AttachmentBody, MediaAttachment, MediaSendKind};
use bytes::Bytes;
use futures_util::Stream;
use uuid::Uuid;

use crate::dto::MediaUploadKindDto;
use crate::response::ApiError;
use crate::sender::SendError;

/// Raw upload request body as a fallible byte stream.
pub type UploadStream = Pin<Box<dyn Stream<Item = Result<Bytes, axum::Error>> + Send + 'static>>;

/// The largest image a pack takes (ADR 0156 section 5). It is checked whole in
/// memory.
pub const MAX_PACK_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Metadata needed to stage one media upload.
#[derive(Debug, Clone)]
pub struct StageUploadRequest {
    pub account_id: Uuid,
    pub kind: MediaUploadKindDto,
    pub filename: String,
    pub content_type: Option<String>,
    /// The request's `Content-Length`, when it sent one. Only a hint: a
    /// known oversized length is refused before staging starts, and the
    /// streamed byte count is enforced either way, so a wrong or absent
    /// length cannot get past the limit (ADR 0143 section 5).
    pub declared_bytes: Option<u64>,
}

/// Normalized metadata returned after a successful stage operation.
#[derive(Debug, Clone)]
pub struct StagedUpload {
    pub upload_id: Uuid,
    pub kind: MediaUploadKindDto,
    pub filename: String,
    pub content_type: Option<String>,
    pub size_bytes: u64,
    pub expires_at: String,
}

/// Bytes and metadata for a staged upload that has been claimed for sending.
#[derive(Debug, Clone)]
pub struct ClaimedUpload {
    pub upload_id: Uuid,
    pub kind: MediaUploadKindDto,
    pub filename: String,
    pub content_type: Option<String>,
    pub size_bytes: u64,
    pub bytes: Vec<u8>,
}

/// A staged upload claimed for a media send without reading it (ADR 0143
/// section 4): its bytes stay in the staging file, which the send streams.
#[derive(Debug, Clone)]
pub struct ClaimedFile {
    pub upload_id: Uuid,
    pub kind: MediaUploadKindDto,
    pub filename: String,
    pub content_type: Option<String>,
    /// The file's length, checked against the staged row when claimed.
    pub size_bytes: u64,
    pub body: ClaimedBody,
}

/// Where a [`ClaimedFile`]'s bytes are.
#[derive(Debug, Clone)]
pub enum ClaimedBody {
    /// The staging file, immutable while the upload is claimed.
    File(std::path::PathBuf),
    /// Read whole, by a service with no staging files.
    Bytes(Vec<u8>),
}

impl From<ClaimedUpload> for ClaimedFile {
    fn from(upload: ClaimedUpload) -> Self {
        Self {
            upload_id: upload.upload_id,
            kind: upload.kind,
            filename: upload.filename,
            content_type: upload.content_type,
            size_bytes: upload.size_bytes,
            body: ClaimedBody::Bytes(upload.bytes),
        }
    }
}

/// Every consumer of a claimed upload (`send_media`, `set_room_avatar`, and
/// future M19f profile-avatar routes) needs the same bytes handed to the
/// outbound-message/room-settings gateway as a [`MediaAttachment`]; sharing
/// this conversion keeps that mapping in one place instead of re-deriving it
/// per handler.
impl From<ClaimedUpload> for MediaAttachment {
    fn from(upload: ClaimedUpload) -> Self {
        MediaAttachment {
            kind: match upload.kind {
                MediaUploadKindDto::Image => MediaSendKind::Image,
                MediaUploadKindDto::File => MediaSendKind::File,
                MediaUploadKindDto::Video => MediaSendKind::Video,
                MediaUploadKindDto::Audio => MediaSendKind::Audio,
            },
            filename: upload.filename,
            content_type: upload.content_type,
            size_bytes: upload.size_bytes,
            body: AttachmentBody::Bytes(upload.bytes),
            width: None,
            height: None,
            duration_ms: None,
            thumbnail: None,
        }
    }
}

/// Inspect a claimed image while the sender uploads the original (ADR 0142
/// section 5). Failures return the metadata that could be read in time.
#[async_trait]
pub trait SendThumbnailer: Send + Sync {
    async fn inspect(
        &self,
        account_id: Uuid,
        room_id: &str,
        upload_id: Uuid,
        generate: bool,
    ) -> axon_core::SendImageMetadata;
}

/// What [`StagedUploadService::claim_send_thumbnail`] made of a client's
/// thumbnail. Either way the upload is claimed, and the caller settles it with
/// the send (ADR 0142 section 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendThumbnail {
    /// Validated and normalised to ADR 0142 section 2.
    Ready(axon_core::MediaThumbnail),
    /// The budget ran out before the work finished: the decoder pool was busy
    /// or the image was slow. Not the client's fault, so the send goes on
    /// without a thumbnail. The reason is a log `error_kind`.
    Skipped(&'static str),
}

/// What can go wrong while staging or deleting upload bytes.
#[derive(Debug)]
pub enum StageUploadError {
    /// Malformed request metadata or body stream. -> `400`.
    Invalid(String),
    /// The account or upload does not exist. -> `404`.
    NotFound(String),
    /// The account exists but cannot accept mutations. -> `403`.
    Forbidden(String),
    /// The body exceeded the account's effective upload limit (ADR 0143
    /// section 6). -> `413`.
    TooLarge { cap: u64 },
    /// The client upload timed out: no staging writer came free, its body
    /// stalled, or finalising it took too long (ADR 0143 section 5). -> `503`.
    Timeout(String),
    /// A bounded generated-upload quota is full. -> `503`.
    Capacity,
    /// Staging already holds `media.max_staged_upload_bytes` (ADR 0143
    /// section 6). -> `503`.
    BudgetFull,
    /// Local filesystem/database failure. Logged and returned as a generic `500`.
    Internal(String),
}

impl StageUploadError {
    pub fn diagnostic_kind(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::NotFound(_) => "not_found",
            Self::Forbidden(_) => "forbidden",
            Self::TooLarge { .. } => "too_large",
            Self::Timeout(_) => "timeout",
            Self::Capacity => "quota",
            Self::BudgetFull => "staging_budget",
            Self::Internal(_) => "internal",
        }
    }
}

/// Stages and deletes client-originated upload bytes.
#[async_trait]
pub trait StagedUploadService: Send + Sync {
    /// Read a verified thumbnail without claiming/consuming it. Wrong-account,
    /// expired, sending, consumed and missing bytes all return NotFound.
    async fn read_preview_upload(
        &self,
        _account_id: Uuid,
        _upload_id: Uuid,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        Err(StageUploadError::NotFound("thumbnail not found".into()))
    }

    /// Claim a thumbnail with a 2 MiB read cap and verified raster metadata.
    /// Implementations must reject before allocating from the ordinary upload
    /// size. On validation/read failure, release their own acquired claim.
    async fn claim_preview_upload(
        &self,
        _account_id: Uuid,
        _upload_id: Uuid,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        Err(StageUploadError::Invalid(
            "preview images unavailable".into(),
        ))
    }

    /// Claim an image for a pack (ADR 0156 section 5): a PNG, JPEG, GIF or
    /// WebP by its bytes, whatever its declared kind and type, of at most
    /// [`MAX_PACK_IMAGE_BYTES`], with its dimensions read from it. `Err` means
    /// nothing is left claimed.
    async fn claim_pack_image(
        &self,
        _account_id: Uuid,
        _upload_id: Uuid,
    ) -> Result<axon_core::image_pack::edit::PackUpload, StageUploadError> {
        Err(StageUploadError::Invalid("pack images unavailable".into()))
    }

    /// Claim a client-supplied thumbnail for `send-media` (ADR 0142 section
    /// 4): claim it first (reading at most 2 MiB), then wait for a decoder
    /// permit, validate it as [`claim_preview_upload`] does, and normalise it
    /// to ADR 0142 section 2, all within `budget`.
    ///
    /// `Ok` means the upload is claimed, whether or not it is
    /// [`SendThumbnail::Ready`], and the caller settles it. `Err` means
    /// nothing is left claimed: the claim failed, or the image failed
    /// validation and was released.
    ///
    /// [`claim_preview_upload`]: Self::claim_preview_upload
    async fn claim_send_thumbnail(
        &self,
        _account_id: Uuid,
        _upload_id: Uuid,
        _budget: std::time::Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        Err(StageUploadError::Invalid(
            "send thumbnails unavailable".into(),
        ))
    }

    async fn stage_upload(
        &self,
        request: StageUploadRequest,
        body: UploadStream,
    ) -> Result<StagedUpload, StageUploadError>;

    async fn delete_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError>;

    async fn claim_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<ClaimedUpload, StageUploadError>;

    /// Claim an upload for a media send without reading it, as
    /// [`claim_upload`](Self::claim_upload) claims it otherwise: the same
    /// ownership, state and limit checks, and the claim is released when they
    /// fail. The file's length must match the staged row. The default reads
    /// the upload whole, for a service with no staging files.
    async fn claim_upload_file(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<ClaimedFile, StageUploadError> {
        self.claim_upload(account_id, upload_id)
            .await
            .map(ClaimedFile::from)
    }

    /// An asynchronous send's original (ADR 0143 section 2), which the store
    /// claimed for the send: [`claim_upload_file`](Self::claim_upload_file)'s
    /// checks, against the account's latest limit, without claiming or
    /// releasing it. The send settles its own claims.
    async fn check_claimed_file(
        &self,
        _row: &axon_store::MediaUpload,
    ) -> Result<ClaimedFile, StageUploadError> {
        Err(StageUploadError::Invalid(
            "asynchronous sends unavailable".into(),
        ))
    }

    /// An asynchronous send's client thumbnail, which the store claimed for
    /// the send: [`claim_send_thumbnail`](Self::claim_send_thumbnail)'s
    /// validation and normalisation within `budget`, without claiming or
    /// releasing it.
    async fn check_claimed_thumbnail(
        &self,
        _row: &axon_store::MediaUpload,
        _budget: std::time::Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        Err(StageUploadError::Invalid(
            "asynchronous sends unavailable".into(),
        ))
    }

    /// An asynchronous send's preview image, which the store claimed for the
    /// send: [`claim_preview_upload`](Self::claim_preview_upload)'s
    /// validation, without claiming or releasing it.
    async fn check_claimed_preview(
        &self,
        _row: &axon_store::MediaUpload,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        Err(StageUploadError::Invalid(
            "asynchronous sends unavailable".into(),
        ))
    }

    /// Remove the files of uploads whose rows a settled asynchronous send
    /// deleted, as [`complete_upload`](Self::complete_upload) does for one.
    /// A file that cannot be removed now stays counted against the staging
    /// budget, and the expiry sweeper's pass over row-less files retries it.
    async fn remove_consumed_files(&self, _rows: &[axon_store::MediaUpload]) {}

    async fn complete_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError>;

    async fn release_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError>;
}

/// Claims `upload_id`, runs `mutate` against the resulting attachment, then
/// completes the staged upload on success or releases it on failure — the
/// claim → mutate → complete-or-release control flow shared by every route
/// that consumes a staged upload (`send_media`, room avatar set, account
/// avatar set). A failed claim propagates immediately (nothing was claimed
/// yet to release); a failed complete/release afterward is logged (`verb`
/// names the mutation in the log line) but never overrides the caller's own
/// success/failure result — completion/release are best-effort bookkeeping,
/// not fatal to the request, mirroring every existing staged-upload route's
/// established behavior.
pub(crate) async fn with_staged_upload<T, F, Fut>(
    uploads: &dyn StagedUploadService,
    account_id: Uuid,
    upload_id: Uuid,
    verb: &str,
    mutate: F,
) -> Result<T, ApiError>
where
    F: FnOnce(MediaAttachment) -> Fut,
    Fut: Future<Output = Result<T, SendError>>,
{
    let upload = uploads.claim_upload(account_id, upload_id).await?;
    let attachment: MediaAttachment = upload.into();
    let result = mutate(attachment).await;
    settle_upload(uploads, account_id, upload_id, verb, result.is_ok()).await;
    Ok(result?)
}

/// Consume a claimed upload that was `used`, or release it for another try.
/// See [`with_staged_upload`] for why a failure here is only logged.
pub(crate) async fn settle_upload(
    uploads: &dyn StagedUploadService,
    account_id: Uuid,
    upload_id: Uuid,
    verb: &str,
    used: bool,
) {
    if used {
        if let Err(err) = uploads.complete_upload(account_id, upload_id).await {
            tracing::warn!(
                account_id = %account_id,
                upload_id = %upload_id,
                error = ?err,
                "{verb} but failed to consume staged upload"
            );
        }
    } else if let Err(release_err) = uploads.release_upload(account_id, upload_id).await {
        tracing::warn!(
            account_id = %account_id,
            upload_id = %upload_id,
            error = ?release_err,
            "failed to release staged upload after {verb} failure"
        );
    }
}
