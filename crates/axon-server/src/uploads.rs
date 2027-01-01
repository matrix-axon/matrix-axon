//! Composition-root staged-upload service (M15a, ADR 0059).
//!
//! This adapter satisfies `axon-api`'s upload port by streaming request bytes to
//! a durable staging directory and recording the metadata row in `axon-store`.
//!
//! M15c (GH #286) adds the pruning/reconciliation leg: [`reconcile_boot`] runs
//! once at boot, before the HTTP listener binds (resetting stale `sending`
//! rows, pruning orphan files, and sweeping already-expired staged rows), and
//! [`spawn_expiry_sweeper`] then repeats that same expiry sweep periodically
//! for the rest of the process's life.
//!
//! [`reconcile_boot`]: FilesystemStagedUploads::reconcile_boot

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axon_api::{
    ClaimedUpload, SendThumbnail, StageUploadError, StageUploadRequest, StagedUpload,
    StagedUploadService, UploadLimitProvider, UploadStream, MAX_PACK_IMAGE_BYTES,
};
use axon_core::image_pack::edit::PackUpload;
use axon_core::MediaConfig;
use axon_store::{AccountState, MediaUploadKind, NewMediaUpload, Store};
use chrono::{TimeDelta, Utc};
use futures_util::StreamExt;
use tokio::io::AsyncReadExt;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::staging_budget::{BudgetError, Reservation, StagingBudget};

// Recovery validates bounded rasters on a separate CPU/memory budget. Raising
// the configured upload-writer count must not increase concurrent decodes.
const MAX_CONCURRENT_PREVIEW_RECOVERY: usize = 4;

pub(crate) fn validate_preview_image(
    upload: ClaimedUpload,
) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
    decode_preview_image(upload).map(|decoded| decoded.preview)
}

/// Bytes the preview decoder may allocate.
const PREVIEW_MAX_ALLOC: u64 = 32 * 1024 * 1024;

/// A preview image that passed validation, with its decoded pixels and its
/// EXIF orientation, for the callers that go on to normalise it.
pub(crate) struct DecodedPreview {
    pub preview: axon_core::link_preview::PreviewImage,
    pub image: image::DynamicImage,
    pub orientation: image::metadata::Orientation,
}

/// Validate a read preview image on the blocking pool, holding `permit`
/// until the decode ends.
async fn validate_preview_with(
    permit: tokio::sync::OwnedSemaphorePermit,
    upload: ClaimedUpload,
) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        validate_preview_image(upload)
    })
    .await
    .map_err(|_| StageUploadError::Internal("preview decoder task failed".into()))
    .and_then(|value| value)
}

/// Sniff, check and decode a staged preview image: PNG, JPEG or WebP, a type
/// that matches its bytes, at most 2 MiB and 4,000,000 pixels, decoded under
/// a 32 MiB allocation cap.
pub(crate) fn decode_preview_image(
    upload: ClaimedUpload,
) -> Result<DecodedPreview, StageUploadError> {
    use axon_core::link_preview::{PreviewImage, MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};
    use image::ImageDecoder;
    let invalid = || {
        StageUploadError::Invalid("preview must be a valid PNG, JPEG or WebP image of at most 4,000,000 pixels with matching MIME type".into())
    };
    if upload.kind != axon_api::MediaUploadKindDto::Image
        || upload.bytes.len() as u64 > MAX_IMAGE_BYTES
    {
        return Err(invalid());
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(&upload.bytes))
        .with_guessed_format()
        .map_err(|_| invalid())?;
    let format = reader.format().ok_or_else(invalid)?;
    let mimetype = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::WebP => "image/webp",
        _ => return Err(invalid()),
    };
    if upload.content_type.as_deref().is_some_and(|t| {
        let declared = t.split(';').next().unwrap_or_default().trim();
        !(declared.eq_ignore_ascii_case(mimetype)
            || mimetype == "image/jpeg" && declared.eq_ignore_ascii_case("image/jpg"))
    }) {
        return Err(invalid());
    }
    let (width, height) = reader.into_dimensions().map_err(|_| invalid())?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(invalid());
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&upload.bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(PREVIEW_MAX_ALLOC);
    reader.limits(limits.clone());
    // What `ImageReader::decode` does, but keeping the decoder long enough to
    // read the orientation: reserve the output buffer against the cap, then
    // hand the decoder what is left.
    let mut decoder = reader.into_decoder().map_err(|_| invalid())?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(|_| invalid())?;
    decoder.set_limits(limits).map_err(|_| invalid())?;
    // A broken EXIF block only costs the turn, never the image.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let image = image::DynamicImage::from_decoder(decoder).map_err(|_| invalid())?;
    Ok(DecodedPreview {
        preview: PreviewImage {
            bytes: upload.bytes,
            mimetype: mimetype.into(),
            width,
            height,
        },
        image,
        orientation,
    })
}

/// The longest side an image may declare, which is what readers of packs accept
/// ([`sticker_info`](axon_core::image_pack::sticker_info)).
const MAX_PACK_IMAGE_SIDE: u32 = 16_384;

/// Recognize a pack image by its bytes and read its dimensions as it is shown,
/// turned by its EXIF orientation. Pixels are not decoded.
fn check_pack_image(bytes: Vec<u8>) -> Result<PackUpload, StageUploadError> {
    use image::ImageDecoder;
    let invalid = |reason: &str| StageUploadError::Invalid(format!("pack image: {reason}"));
    let unsupported = || invalid("must be a PNG, JPEG, GIF or WebP image");
    let format = image::guess_format(&bytes).map_err(|_| unsupported())?;
    let mimetype = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Gif => "image/gif",
        image::ImageFormat::WebP => "image/webp",
        _ => return Err(unsupported()),
    };
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PACK_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_PACK_IMAGE_SIDE);
    limits.max_alloc = Some(PREVIEW_MAX_ALLOC);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| invalid("is damaged, or over 16,384 pixels a side"))?;
    let (width, height) = decoder.dimensions();
    if [width, height]
        .iter()
        .any(|side| !(1..=MAX_PACK_IMAGE_SIDE).contains(side))
    {
        return Err(invalid("must be 1 to 16,384 pixels a side"));
    }
    // A broken EXIF block only costs the turn, never the image.
    let turned = decoder
        .orientation()
        .is_ok_and(crate::send_thumbnail::swaps_sides);
    drop(decoder);
    let (width, height) = if turned {
        (height, width)
    } else {
        (width, height)
    };
    Ok(PackUpload {
        bytes,
        mimetype,
        width,
        height,
    })
}

/// Filesystem-backed staged-upload implementation.
pub struct FilesystemStagedUploads {
    store: Store,
    root: PathBuf,
    max_upload_bytes: u64,
    /// Each account's effective limit (ADR 0143 section 6). `None` stages up
    /// to `max_upload_bytes` for every account.
    upload_limits: Option<Arc<dyn UploadLimitProvider>>,
    /// `media.upload_request_timeout_secs`: the bound on waiting for a
    /// writer, and separately on finalising an upload (ADR 0143 section 5).
    upload_timeout: Duration,
    /// `media.upload_stall_timeout_secs`: the longest an upload's body may go
    /// without any of it reaching the staging file.
    stall_timeout: Duration,
    ttl: Duration,
    /// `media.max_staged_upload_bytes` and what counts against it (ADR 0143
    /// section 6).
    budget: Arc<StagingBudget>,
    /// Serialises rebuilding `budget` when it is not ready.
    budget_rebuild: tokio::sync::Mutex<()>,
    concurrent_uploads: Arc<Semaphore>,
    recovery_reads: Arc<Semaphore>,
    /// `config.max_concurrent_uploads`, kept alongside the semaphore purely for
    /// logging context — `Semaphore` doesn't expose its original capacity.
    concurrent_uploads_total: usize,
}

impl FilesystemStagedUploads {
    /// Undo [`StagedUploadService::claim_send_thumbnail`]'s claim before it
    /// returns `Err`, which promises the caller nothing is left claimed.
    async fn release_claimed_thumbnail(&self, account_id: Uuid, upload_id: Uuid) {
        if self
            .store
            .release_sending_media_upload(account_id, upload_id)
            .await
            .is_err()
        {
            tracing::warn!(%account_id, %upload_id, "failed to release a send thumbnail; boot reconciliation will");
        }
    }

    /// A staging slot for decoding a preview image, within
    /// `media.upload_request_timeout_secs`.
    async fn preview_decoder_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StageUploadError> {
        tokio::time::timeout(
            self.upload_timeout,
            self.concurrent_uploads.clone().acquire_owned(),
        )
        .await
        .map_err(|_| StageUploadError::Timeout("preview decoder capacity timed out".into()))?
        .map_err(|_| StageUploadError::Internal("preview decoder capacity closed".into()))
    }

    /// Validate a client thumbnail that is read and claimed, and normalise it
    /// to ADR 0142 section 2, within `budget` for the decoder permit wait,
    /// the decode, the normalisation and the encode. Neither claims nor
    /// releases anything.
    async fn normalise_send_thumbnail(
        &self,
        upload: ClaimedUpload,
        budget: Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        let deadline = tokio::time::Instant::now() + budget;
        let Ok(permit) =
            tokio::time::timeout_at(deadline, self.concurrent_uploads.clone().acquire_owned())
                .await
        else {
            return Ok(SendThumbnail::Skipped("decoder_busy"));
        };
        let Ok(permit) = permit else {
            // Closed only at shutdown.
            return Err(StageUploadError::Internal(
                "thumbnail decoder capacity closed".into(),
            ));
        };
        // The work keeps its permit until it finishes, even once the budget
        // has run out and nobody waits for it: a timed-out thumbnail still
        // occupies one staging slot (of `media.max_concurrent_uploads`) until
        // its decode ends, which bounds how many decodes run at once.
        let work = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let decoded = decode_preview_image(upload)?;
            crate::send_thumbnail::normalise(&decoded.image, decoded.orientation)
                .map_err(|_| StageUploadError::Invalid("thumbnail could not be re-encoded".into()))
        });
        match tokio::time::timeout_at(deadline, work).await {
            Err(_) => Ok(SendThumbnail::Skipped("budget_expired")),
            Ok(Err(_)) => Err(StageUploadError::Internal(
                "thumbnail decoder task failed".into(),
            )),
            Ok(Ok(result)) => result.map(SendThumbnail::Ready),
        }
    }

    /// A cap is checked against both DB metadata and bytes actually read.
    /// The owning API task is not cancelled on HTTP disconnect; failures here
    /// release only the claim this invocation acquired.
    async fn claim_bounded(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
        cap: u64,
    ) -> Result<ClaimedUpload, StageUploadError> {
        let row = self
            .store
            .claim_staged_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| StageUploadError::NotFound("upload not found".into()))?;
        let result = Self::read_bounded(row, cap).await;
        if result.is_err()
            && self
                .store
                .release_sending_media_upload(account_id, upload_id)
                .await
                .is_err()
        {
            tracing::warn!(%account_id, %upload_id, "failed to release unreadable or over-limit staged upload");
        }
        result
    }
    /// [`read_bounded`](Self::read_bounded)'s checks without the read: the
    /// staged size is within `cap` and the file on disk has that length.
    async fn checked_file(
        row: axon_store::MediaUpload,
        cap: u64,
    ) -> Result<axon_api::ClaimedFile, StageUploadError> {
        let size = u64::try_from(row.size_bytes)
            .ok()
            .filter(|size| *size <= cap)
            .ok_or(StageUploadError::TooLarge { cap })?;
        let metadata = tokio::fs::metadata(&row.path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StageUploadError::NotFound("upload file not found".into())
            } else {
                internal(e)
            }
        })?;
        if !metadata.is_file() || metadata.len() != size {
            return Err(StageUploadError::Invalid(
                "staged upload size mismatch".into(),
            ));
        }
        Ok(axon_api::ClaimedFile {
            upload_id: row.upload_id,
            kind: Self::to_api_kind(row.kind),
            filename: row.filename,
            content_type: row.content_type,
            size_bytes: size,
            body: axon_api::ClaimedBody::File(PathBuf::from(row.path)),
        })
    }

    async fn read_bounded(
        row: axon_store::MediaUpload,
        cap: u64,
    ) -> Result<ClaimedUpload, StageUploadError> {
        let upload_id = row.upload_id;
        if row.size_bytes < 0 || row.size_bytes as u64 > cap {
            return Err(StageUploadError::TooLarge { cap });
        }
        let file = tokio::fs::File::open(&row.path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StageUploadError::NotFound("upload file not found".into())
            } else {
                internal(e)
            }
        })?;
        let mut bytes = Vec::new();
        file.take(cap.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(internal)?;
        if bytes.len() as u64 > cap {
            return Err(StageUploadError::TooLarge { cap });
        }
        if bytes.len() as i64 != row.size_bytes {
            return Err(StageUploadError::Invalid(
                "staged upload size mismatch".into(),
            ));
        }
        Ok(ClaimedUpload {
            upload_id,
            kind: Self::to_api_kind(row.kind),
            filename: row.filename,
            content_type: row.content_type,
            size_bytes: bytes.len() as u64,
            bytes,
        })
    }
    pub fn new(store: Store, config: &MediaConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            config.max_concurrent_uploads > 0,
            "media.max_concurrent_uploads must be greater than zero"
        );
        anyhow::ensure!(
            config.staged_upload_ttl_secs > 0,
            "media.staged_upload_ttl_secs must be greater than zero"
        );
        anyhow::ensure!(
            config.upload_stall_timeout_secs > 0,
            "media.upload_stall_timeout_secs must be greater than zero"
        );
        Ok(Self {
            store,
            root: config.uploads_dir.clone(),
            max_upload_bytes: config.max_upload_bytes,
            upload_limits: None,
            upload_timeout: Duration::from_secs(config.upload_request_timeout_secs),
            stall_timeout: Duration::from_secs(config.upload_stall_timeout_secs),
            ttl: Duration::from_secs(config.staged_upload_ttl_secs),
            budget: StagingBudget::new(config.staged_upload_budget()?),
            budget_rebuild: tokio::sync::Mutex::new(()),
            concurrent_uploads: Arc::new(Semaphore::new(config.max_concurrent_uploads)),
            recovery_reads: Arc::new(Semaphore::new(MAX_CONCURRENT_PREVIEW_RECOVERY)),
            concurrent_uploads_total: config.max_concurrent_uploads,
        })
    }

    /// Stage and claim against each account's effective limit, the lower of
    /// `media.max_upload_bytes` and the homeserver's `m.upload.size` (ADR 0143
    /// section 6).
    pub fn with_upload_limits(mut self, limits: Arc<dyn UploadLimitProvider>) -> Self {
        self.upload_limits = Some(limits);
        self
    }

    /// The largest upload `account_id` may stage or send now. Never above
    /// `media.max_upload_bytes`, whatever the provider says.
    fn upload_cap(&self, account_id: Uuid) -> u64 {
        self.upload_limits
            .as_ref()
            .and_then(|limits| limits.upload_limit(account_id))
            .map_or(self.max_upload_bytes, |limit| {
                limit.max_bytes.min(self.max_upload_bytes)
            })
    }

    /// An upload needs an account that exists (`404`) and is active (`403`).
    async fn check_account(&self, account_id: Uuid) -> Result<(), StageUploadError> {
        let account = self.store.get_account(account_id).await.map_err(internal)?;
        let Some(account) = account else {
            return Err(StageUploadError::NotFound("account not found".to_owned()));
        };
        if account.state != AccountState::Active {
            return Err(StageUploadError::Forbidden(format!(
                "account {account_id} is not active"
            )));
        }
        Ok(())
    }

    /// Rebuild the staging budget from the rows unless it is ready (ADR 0143
    /// section 6). [`Self::reconcile_boot`] does it before the listener
    /// binds; if that failed, the next upload retries it before reserving.
    pub(crate) async fn rebuild_budget(&self) -> Result<(), StageUploadError> {
        let _rebuilding = self.budget_rebuild.lock().await;
        if self.budget.is_ready() {
            return Ok(());
        }
        let rows = self
            .store
            .list_media_upload_footprints()
            .await
            .map_err(internal)?;
        let files = rows.len();
        self.budget.rebuild(rows.into_iter().map(|row| {
            (
                row.upload_id,
                u64::try_from(row.size_bytes).unwrap_or_default(),
                PathBuf::from(row.path),
            )
        }));
        tracing::info!(
            files,
            staged_bytes = self.budget.used(),
            max_staged_upload_bytes = self.budget.capacity(),
            "staged-upload budget rebuilt from the rows"
        );
        Ok(())
    }

    /// Wait for a staging writer, at most `upload_request_timeout_secs` (ADR
    /// 0143 section 5).
    async fn acquire_writer(
        &self,
        account_id: Uuid,
    ) -> Result<OwnedSemaphorePermit, StageUploadError> {
        let queued_at = Instant::now();
        let available_permits = self.concurrent_uploads.available_permits();
        let permit = tokio::time::timeout(
            self.upload_timeout,
            self.concurrent_uploads.clone().acquire_owned(),
        )
        .await
        .map_err(|_| {
            tracing::warn!(
                account_id = %account_id,
                timeout_secs = self.upload_timeout.as_secs(),
                max_concurrent_uploads = self.concurrent_uploads_total,
                "stage_upload refused: no staging writer came free"
            );
            StageUploadError::Timeout(format!(
                "no upload slot came free within {}s",
                self.upload_timeout.as_secs()
            ))
        })?
        .map_err(|err| StageUploadError::Internal(err.to_string()))?;
        let wait = queued_at.elapsed();
        // Anything more than trivial wait means every permit was in use — worth
        // knowing even on success, since it's the leading signal that uploads are
        // backing up (a slow/stuck upload elsewhere, or genuine load).
        if wait > Duration::from_millis(50) {
            tracing::warn!(
                account_id = %account_id,
                wait_ms = wait.as_millis(),
                available_permits_before_wait = available_permits,
                max_concurrent_uploads = self.concurrent_uploads_total,
                "stage_upload waited for a concurrent-upload permit"
            );
        }
        Ok(permit)
    }

    /// Admit one upload and write it: check the account, reserve from the
    /// budget, wait for a writer, then hand the rest to a [`StagingJob`]
    /// task.
    ///
    /// The checks that can refuse come before the writer, so neither an
    /// account lookup nor a full budget holds one of the writers.
    ///
    /// The task owns the writer and the reservation, so a caller that goes
    /// away (a disconnected client) cannot release either while a write is
    /// still running or its file is still on disk.
    async fn stage(
        &self,
        request: StageUploadRequest,
        body: UploadStream,
        generated: bool,
        cap: u64,
    ) -> Result<StagedUpload, StageUploadError> {
        let account_id = request.account_id;
        self.check_account(account_id).await?;
        self.rebuild_budget().await?;
        // A declared length is reserved whole up front, so a body that
        // cannot fit is refused before any of it is written. The rest is
        // reserved as it arrives; an unknown length is refused now if not
        // one more byte fits.
        let declared = request.declared_bytes.unwrap_or_default().min(cap);
        let reservation = self
            .budget
            .try_reserve(declared)
            .map_err(|err| budget_refusal(&self.budget, account_id, declared, err))?;
        let permit = self.acquire_writer(account_id).await?;
        let job = StagingJob {
            store: self.store.clone(),
            budget: self.budget.clone(),
            root: self.root.clone(),
            ttl: self.ttl,
            stall: self.stall_timeout,
            finalize: self.upload_timeout,
            cap,
            generated,
            request,
        };
        let (respond, answer) = oneshot::channel();
        tokio::spawn(job.run(body, permit, reservation, respond));
        answer.await.unwrap_or_else(|_| {
            Err(StageUploadError::Internal(
                "staging task ended without an answer".into(),
            ))
        })
    }

    pub(crate) async fn stage_generated_preview(
        &self,
        request: StageUploadRequest,
        body: UploadStream,
    ) -> Result<StagedUpload, StageUploadError> {
        // Generated previews are server-made images well under any limit, so
        // they keep Axon's own cap.
        self.stage(request, body, true, self.max_upload_bytes).await
    }

    fn to_api_kind(kind: MediaUploadKind) -> axon_api::MediaUploadKindDto {
        kind.into()
    }

    /// Boot-time reconcile for the M15c staged-upload leaks (ADR 0059, GH
    /// #286). Three independent sweeps, each resilient by construction — a
    /// failure is logged and never blocks boot:
    ///
    /// - Reset every row a crash left in `sending` back to `staged` (see
    ///   [`Store::reconcile_sending_media_uploads`]).
    /// - Remove staged-upload files under the uploads root with no matching
    ///   row in any state (see [`Self::prune_orphan_files`]).
    /// - Delete already-expired staged rows and unlink their files (see
    ///   [`Self::sweep_expired`]) — the same work
    ///   [`spawn_expiry_sweeper`] repeats periodically, but a boot-time crash
    ///   loop tighter than `EXPIRY_SWEEP_INTERVAL` would otherwise never
    ///   reach that first periodic tick.
    ///
    /// Must run before the HTTP listener binds, like every other boot
    /// reconcile in Axon: the reset and orphan-file sweeps assume no
    /// concurrent upload traffic, so a `.tmp` partial write (only ever
    /// transient mid-request) is always safe to remove.
    ///
    /// The reset-to-`staged` sweep runs before the expiry sweep, so a row
    /// that was mid-send at crash time *and* already past its original
    /// `expires_at` (claiming doesn't extend it) is reset and then
    /// immediately deleted with its file in the same `reconcile_boot` call,
    /// never surfacing as `staged` in between. Intentional at the default 24h
    /// TTL — a crash-wedged send is almost always well past due for a fresh
    /// upload attempt by the time axon restarts.
    pub async fn reconcile_boot(&self) {
        match self.store.reconcile_sending_media_uploads().await {
            Ok(0) => {}
            Ok(count) => tracing::info!(
                count,
                "staged-upload reconcile: reset stale 'sending' rows to 'staged'"
            ),
            Err(err) => tracing::error!(
                error = %err,
                "staged-upload reconcile: resetting 'sending' rows failed; skipping"
            ),
        }
        self.prune_orphan_files().await;
        self.sweep_expired().await;
        // What is left on disk now is the rows' files: count them before
        // the first reservation (ADR 0143 section 6). A failure here is
        // retried by the next upload.
        if let Err(err) = self.rebuild_budget().await {
            tracing::error!(
                error = ?err,
                "staged-upload reconcile: rebuilding the staging budget failed; the next upload retries"
            );
        }
    }

    /// Remove files under the uploads root with no matching `media_uploads`
    /// row in any state — the mirror of `axon-sync`'s
    /// `prune_orphan_store_dirs`/`prune_orphan_media_dirs`, keyed off row
    /// existence the same way. A `stage_upload` that fails or times out
    /// after the rename is *not* what this catches — its `StagingJob`
    /// removes the file under either name before giving back its writer.
    /// What this catches is what the job can't: a `.{uuid}.tmp` (or
    /// already-renamed, row-less) file left behind by a hard crash, where
    /// cleanup never runs (`kill -9`), or by a failed unlink. Never returns
    /// an error — a GC failure must not block boot.
    async fn prune_orphan_files(&self) {
        let known: HashSet<(Uuid, Uuid)> = match self.store.list_media_upload_ids().await {
            Ok(ids) => ids.into_iter().collect(),
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "staged-upload orphan scan: listing rows failed; skipping"
                );
                return;
            }
        };

        let mut account_dirs = match tokio::fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            // No uploads dir yet (no upload has ever been staged) — nothing to prune.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    dir = %self.root.display(),
                    "staged-upload orphan scan: reading uploads dir failed; skipping"
                );
                return;
            }
        };

        loop {
            let account_entry = match account_dirs.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    tracing::error!(
                        error = %err,
                        "staged-upload orphan scan: reading uploads dir entry failed; stopping"
                    );
                    break;
                }
            };

            let name = account_entry.file_name();
            // Non-UTF-8 or non-uuid names can't be one of our account dirs — leave them.
            let Some(name) = name.to_str() else { continue };
            let Ok(account_id) = Uuid::parse_str(name) else {
                continue;
            };
            match account_entry.file_type().await {
                Ok(ft) if ft.is_dir() => {}
                Ok(_) => continue,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        entry = %account_entry.path().display(),
                        "staged-upload orphan scan: stat failed; skipping"
                    );
                    continue;
                }
            }

            prune_orphan_files_in_account_dir(&account_entry.path(), account_id, &known).await;
        }
    }
}

/// Remove row-less files inside one account's upload directory, then the
/// directory itself if that leaves it empty. Split out of
/// [`FilesystemStagedUploads::prune_orphan_files`] to keep each loop level
/// flat; see that method's docs for what "row-less" covers.
async fn prune_orphan_files_in_account_dir(
    dir: &Path,
    account_id: Uuid,
    known: &HashSet<(Uuid, Uuid)>,
) {
    let mut files = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(
                error = %err,
                dir = %dir.display(),
                "staged-upload orphan scan: reading account dir failed; skipping"
            );
            return;
        }
    };
    loop {
        let file_entry = match files.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    dir = %dir.display(),
                    "staged-upload orphan scan: reading account dir entry failed; stopping"
                );
                break;
            }
        };

        let file_name = file_entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        // A finalized upload file is `<uuid>`; a partial write in progress is
        // `.{uuid}.tmp` (see `StagingFile::create`).
        let id_str = file_name
            .strip_prefix('.')
            .and_then(|rest| rest.strip_suffix(".tmp"))
            .unwrap_or(file_name);
        let Ok(upload_id) = Uuid::parse_str(id_str) else {
            continue;
        };
        if known.contains(&(account_id, upload_id)) {
            continue;
        }

        let path = file_entry.path();
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {
                tracing::info!(path = %path.display(), "staged-upload orphan scan: pruned row-less file")
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!(
                error = %err,
                path = %path.display(),
                "staged-upload orphan scan: failed to prune file"
            ),
        }
    }

    // Reclaim the account dir itself once every file under it is gone —
    // otherwise a long-deleted account (whose row, and so every upload row
    // under it, cascaded away) leaves an empty `<account_id>/` behind
    // forever. `StagingFile::create` recreates it on demand, so this is safe
    // even for a still-active account that simply has no staged uploads
    // right now. `DirectoryNotEmpty` is the expected/common case (a live
    // upload, or a non-uuid stray file, is still in there) — not an error.
    match tokio::fs::remove_dir(dir).await {
        Ok(()) => {
            tracing::info!(dir = %dir.display(), "staged-upload orphan scan: pruned empty account dir")
        }
        Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(
            error = %err,
            dir = %dir.display(),
            "staged-upload orphan scan: failed to prune empty account dir"
        ),
    }
}

#[async_trait]
impl StagedUploadService for FilesystemStagedUploads {
    async fn read_preview_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        let permit = tokio::time::timeout(
            self.upload_timeout,
            self.recovery_reads.clone().acquire_owned(),
        )
        .await
        .map_err(|_| StageUploadError::Timeout("thumbnail capacity timed out".into()))?
        .map_err(|_| StageUploadError::Internal("thumbnail capacity closed".into()))?;
        if !self
            .store
            .get_account(account_id)
            .await
            .map_err(internal)?
            .is_some_and(|account| account.state == AccountState::Active)
        {
            return Err(StageUploadError::NotFound("thumbnail not found".into()));
        }
        let row = self
            .store
            .get_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
            .filter(|r| {
                // Both source-supplied and generated thumbnails are recoverable.
                // generated_preview attributes quota usage, not read access.
                r.state == axon_store::MediaUploadState::Staged && r.expires_at > Utc::now()
            })
            .ok_or_else(|| StageUploadError::NotFound("thumbnail not found".into()))?;
        let upload = Self::read_bounded(row, axon_core::link_preview::MAX_IMAGE_BYTES)
            .await
            .map_err(|error| {
                // Corrupt/missing retained bytes are a recovery absence. Sending
                // keeps its existing Invalid classification via claim_bounded.
                if matches!(
                    error,
                    StageUploadError::Invalid(_) | StageUploadError::NotFound(_)
                ) {
                    StageUploadError::NotFound("thumbnail bytes unavailable".into())
                } else {
                    error
                }
            })?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            validate_preview_image(upload)
        })
        .await
        .map_err(|_| StageUploadError::Internal("thumbnail decoder failed".into()))?
    }

    async fn claim_preview_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        let permit = self.preview_decoder_permit().await?;
        let upload = self
            .claim_bounded(
                account_id,
                upload_id,
                axon_core::link_preview::MAX_IMAGE_BYTES,
            )
            .await?;
        let result = validate_preview_with(permit, upload).await;
        if result.is_err()
            && self
                .store
                .release_sending_media_upload(account_id, upload_id)
                .await
                .is_err()
        {
            tracing::warn!(%account_id, %upload_id, "failed to release invalid preview image");
        }
        result
    }

    async fn claim_pack_image(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<PackUpload, StageUploadError> {
        let permit = self.preview_decoder_permit().await?;
        let cap = self.upload_cap(account_id).min(MAX_PACK_IMAGE_BYTES);
        let upload = self.claim_bounded(account_id, upload_id, cap).await?;
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            check_pack_image(upload.bytes)
        })
        .await
        .map_err(|_| StageUploadError::Internal("pack image check failed".into()))
        .and_then(|image| image);
        if result.is_err()
            && self
                .store
                .release_sending_media_upload(account_id, upload_id)
                .await
                .is_err()
        {
            tracing::warn!(%account_id, %upload_id, "failed to release a refused pack image");
        }
        result
    }

    async fn claim_send_thumbnail(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
        budget: Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        // Claim before waiting, so this send owns the row on every path below
        // (ADR 0142 section 4). `claim_bounded` releases its own failures.
        let upload = self
            .claim_bounded(
                account_id,
                upload_id,
                axon_core::link_preview::MAX_IMAGE_BYTES,
            )
            .await?;
        let result = self.normalise_send_thumbnail(upload, budget).await;
        if result.is_err() {
            // `Err` promises nothing is left claimed.
            self.release_claimed_thumbnail(account_id, upload_id).await;
        }
        result
    }

    async fn stage_upload(
        &self,
        request: StageUploadRequest,
        body: UploadStream,
    ) -> Result<StagedUpload, StageUploadError> {
        let account_id = request.account_id;
        let cap = self.upload_cap(account_id);
        // A body that says it is too large is refused before it takes a
        // writer. The streamed count is enforced either way, so a wrong or
        // absent length changes nothing but when the refusal comes. A
        // missing or inactive account still answers as such first.
        if let Some(declared) = request.declared_bytes.filter(|declared| *declared > cap) {
            self.check_account(account_id).await?;
            tracing::debug!(
                account_id = %account_id,
                declared_bytes = declared,
                max_bytes = cap,
                local_max_bytes = self.max_upload_bytes,
                "stage_upload refused: declared length exceeds the upload limit"
            );
            return Err(StageUploadError::TooLarge { cap });
        }
        let started_at = Instant::now();
        let result = self.stage(request, body, false, cap).await;
        match &result {
            Ok(staged) => tracing::info!(
                account_id = %account_id,
                upload_id = %staged.upload_id,
                size_bytes = staged.size_bytes,
                elapsed_ms = started_at.elapsed().as_millis(),
                "stage_upload completed"
            ),
            Err(err) => tracing::warn!(
                account_id = %account_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                max_bytes = cap,
                error = ?err,
                "stage_upload failed"
            ),
        }
        result
    }

    async fn delete_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError> {
        let Some(row) = self
            .store
            .delete_staged_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
        else {
            return Err(StageUploadError::NotFound("upload not found".to_owned()));
        };
        self.remove_staged_file(&row).await;
        Ok(())
    }

    async fn claim_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<ClaimedUpload, StageUploadError> {
        // The limit can drop after staging (the homeserver's answer arrives
        // or changes), so recheck the latest known one before the send.
        self.claim_bounded(account_id, upload_id, self.upload_cap(account_id))
            .await
    }

    async fn claim_upload_file(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<axon_api::ClaimedFile, StageUploadError> {
        let cap = self.upload_cap(account_id);
        let row = self
            .store
            .claim_staged_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| StageUploadError::NotFound("upload not found".into()))?;
        let result = Self::checked_file(row, cap).await;
        if result.is_err()
            && self
                .store
                .release_sending_media_upload(account_id, upload_id)
                .await
                .is_err()
        {
            tracing::warn!(%account_id, %upload_id, "failed to release missing or over-limit staged upload");
        }
        result
    }

    async fn check_claimed_file(
        &self,
        row: &axon_store::MediaUpload,
    ) -> Result<axon_api::ClaimedFile, StageUploadError> {
        Self::checked_file(row.clone(), self.upload_cap(row.account_id)).await
    }

    async fn check_claimed_thumbnail(
        &self,
        row: &axon_store::MediaUpload,
        budget: Duration,
    ) -> Result<SendThumbnail, StageUploadError> {
        let upload =
            Self::read_bounded(row.clone(), axon_core::link_preview::MAX_IMAGE_BYTES).await?;
        self.normalise_send_thumbnail(upload, budget).await
    }

    async fn check_claimed_preview(
        &self,
        row: &axon_store::MediaUpload,
    ) -> Result<axon_core::link_preview::PreviewImage, StageUploadError> {
        let permit = self.preview_decoder_permit().await?;
        let upload =
            Self::read_bounded(row.clone(), axon_core::link_preview::MAX_IMAGE_BYTES).await?;
        validate_preview_with(permit, upload).await
    }

    async fn remove_consumed_files(&self, rows: &[axon_store::MediaUpload]) {
        for row in rows {
            self.remove_staged_file(row).await;
        }
    }

    async fn complete_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError> {
        let Some(row) = self
            .store
            .complete_sending_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
        else {
            return Err(StageUploadError::NotFound("upload not found".to_owned()));
        };
        self.remove_staged_file(&row).await;
        Ok(())
    }

    async fn release_upload(
        &self,
        account_id: Uuid,
        upload_id: Uuid,
    ) -> Result<(), StageUploadError> {
        let Some(_row) = self
            .store
            .release_sending_media_upload(account_id, upload_id)
            .await
            .map_err(internal)?
        else {
            return Err(StageUploadError::NotFound("upload not found".to_owned()));
        };
        Ok(())
    }
}

impl FilesystemStagedUploads {
    /// Delete every staged row whose TTL has passed and unlink its file
    /// (M15c, ADR 0059, GH #286): an abandoned staged upload — crash, lost
    /// network, abandoned compose — is never claimed, so nothing else ever
    /// removes it. Called periodically by [`spawn_expiry_sweeper`]; safe to
    /// run at any time (unlike [`Self::reconcile_boot`]) because the DELETE
    /// only ever matches `staged` rows, never `sending`, so an in-flight send
    /// can't be deleted out from under `complete_upload`/`release_upload`.
    pub async fn sweep_expired(&self) {
        let rows = match self.store.delete_expired_media_uploads().await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "staged-upload expiry sweep: query failed; skipping"
                );
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        tracing::info!(
            count = rows.len(),
            "staged-upload expiry sweep: pruning expired staged uploads"
        );
        for row in rows {
            self.remove_staged_file(&row).await;
        }
    }

    /// Remove the file of a row that is gone and stop counting it against
    /// the budget, unless the file is still on disk.
    async fn remove_staged_file(&self, row: &axon_store::MediaUpload) {
        if remove_file_if_exists(Path::new(&row.path)).await {
            self.budget.release(row.upload_id);
        }
    }

    /// Remove the files of tracked uploads whose rows are gone by another
    /// path than staging's own: an account's deletion cascades to its rows
    /// and leaves its files. Also retries a removal that failed earlier.
    /// Run by [`spawn_expiry_sweeper`] after each expiry sweep.
    pub async fn reclaim_rowless_files(&self) {
        // Listed before the rows: a file tracked by then had its row
        // committed before the query, so a row missing from it was deleted.
        let tracked = self.budget.tracked();
        if tracked.is_empty() {
            return;
        }
        let rows: HashSet<Uuid> = match self.store.list_media_upload_ids().await {
            Ok(ids) => ids.into_iter().map(|(_, upload_id)| upload_id).collect(),
            Err(err) => {
                tracing::error!(error = %err, "staged-upload reclaim: listing rows failed; skipping");
                return;
            }
        };
        let mut reclaimed = 0_usize;
        for (upload_id, path) in tracked {
            if !rows.contains(&upload_id)
                && remove_file_if_exists(&path).await
                && self.budget.release(upload_id).is_some()
            {
                reclaimed += 1;
            }
        }
        if reclaimed > 0 {
            tracing::info!(
                count = reclaimed,
                "staged-upload reclaim: removed files whose rows are gone"
            );
        }
    }
}

/// Upper bound on how often [`spawn_expiry_sweeper`] reclaims expired staged
/// uploads (the actual interval is also capped by the configured TTL, down to
/// [`MIN_EXPIRY_SWEEP_INTERVAL`] — see its use in `spawn_expiry_sweeper`).
/// Comfortably fine-grained against the default 24h TTL
/// (`media.staged_upload_ttl_secs`) without being chatty.
const EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// Floor on the TTL-capped sweep interval (see [`spawn_expiry_sweeper`]).
/// `MediaConfig::staged_upload_ttl_secs` is only validated `> 0` — without
/// this floor, a misconfigured TTL of e.g. 1s would run a `DELETE` against
/// Postgres every second for the life of the process.
const MIN_EXPIRY_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// Spawn the background task that periodically sweeps `uploads`'s expired
/// staged rows (see [`FilesystemStagedUploads::sweep_expired`]). Not part of
/// graceful shutdown — like the oauth rate-limit sweeper and the fd
/// diagnostics logger, this is pure maintenance with no state to drain, so
/// it's fine for it to simply stop when the process exits.
pub fn spawn_expiry_sweeper(uploads: Arc<FilesystemStagedUploads>) {
    // A short `media.staged_upload_ttl_secs` should reclaim on roughly its own
    // cadence rather than waiting up to a full `EXPIRY_SWEEP_INTERVAL`; a long
    // (or default 24h) one is unaffected, since claiming is already gated on
    // `expires_at` regardless of when the sweep next runs. Floored at
    // `MIN_EXPIRY_SWEEP_INTERVAL` so a very short TTL can't turn this into a
    // tight polling loop against Postgres.
    let interval = EXPIRY_SWEEP_INTERVAL
        .min(uploads.ttl)
        .max(MIN_EXPIRY_SWEEP_INTERVAL);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        // Unlike the in-memory `oauth::rate_limit::spawn_sweeper` this precedent
        // is modeled on, each tick here awaits DB + filesystem I/O, so a slow
        // sweep should skip backlogged ticks rather than firing them back-to-back.
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await; // first tick fires immediately; skip it, we just booted
        loop {
            tick.tick().await;
            uploads.sweep_expired().await;
            uploads.reclaim_rowless_files().await;
        }
    });
}

/// Log a refused reservation and say why.
fn budget_refusal(
    budget: &StagingBudget,
    account_id: Uuid,
    wanted: u64,
    err: BudgetError,
) -> StageUploadError {
    match err {
        BudgetError::Full => {
            tracing::warn!(
                account_id = %account_id,
                wanted_bytes = wanted,
                staged_bytes = budget.used(),
                max_staged_upload_bytes = budget.capacity(),
                "stage_upload refused: staged upload budget is full"
            );
            StageUploadError::BudgetFull
        }
        // `stage` rebuilds the accounting first, so this is a bug.
        BudgetError::NotReady => {
            StageUploadError::Internal("staged upload accounting is not ready".into())
        }
    }
}

type RowInsert = JoinHandle<Result<Option<axon_store::MediaUpload>, axon_store::StoreError>>;

/// Why a [`StagingJob`] failed, and a row insert still running when its
/// finalisation deadline passed, which the job undoes if it commits.
struct Failure {
    error: StageUploadError,
    late_insert: Option<RowInsert>,
}

impl From<StageUploadError> for Failure {
    fn from(error: StageUploadError) -> Self {
        Self {
            error,
            late_insert: None,
        }
    }
}

/// One upload being written to staging, run as its own task by
/// [`FilesystemStagedUploads::stage`].
struct StagingJob {
    store: Store,
    budget: Arc<StagingBudget>,
    root: PathBuf,
    ttl: Duration,
    stall: Duration,
    finalize: Duration,
    cap: u64,
    generated: bool,
    request: StageUploadRequest,
}

impl StagingJob {
    /// Stage the upload and answer through `respond` as soon as the outcome
    /// is known. On failure, the job then waits for any write still running,
    /// undoes a row that committed after its deadline, and removes the file,
    /// and only then gives back the reserved bytes and the writer (ADR 0143
    /// section 5).
    async fn run(
        self,
        body: UploadStream,
        permit: OwnedSemaphorePermit,
        reservation: Reservation,
        respond: oneshot::Sender<Result<StagedUpload, StageUploadError>>,
    ) {
        let account_id = self.request.account_id;
        let upload_id = Uuid::new_v4();
        let mut file = StagingFile::new(&self.root, account_id, upload_id);
        let mut reservation = Some(reservation);
        match self
            .write_and_commit(&mut file, &mut reservation, body, upload_id)
            .await
        {
            Ok(staged) => {
                let _ = respond.send(Ok(staged));
            }
            Err(Failure { error, late_insert }) => {
                let _ = respond.send(Err(error));
                if let Some(insert) = late_insert {
                    if let Ok(Ok(Some(row))) = insert.await {
                        if let Err(err) = self
                            .store
                            .delete_staged_media_upload(account_id, upload_id)
                            .await
                        {
                            // The row stays, so its file does too, counted
                            // like any staged file until the expiry sweep
                            // removes both.
                            tracing::warn!(%account_id, %upload_id, error = %err, "failed to remove a staged upload row that committed after its deadline; the expiry sweep will remove it and its file");
                            file.keep();
                            if let Some(reservation) = reservation.take() {
                                reservation.commit(
                                    upload_id,
                                    u64::try_from(row.size_bytes).unwrap_or_default(),
                                    file.final_path.clone(),
                                );
                            }
                            drop(permit);
                            return;
                        }
                    }
                }
                if let Some(left) = file.abort().await {
                    // The file could not be removed: it stays counted, as a
                    // file with no row, which the sweeper's reclaim retries.
                    tracing::warn!(%account_id, %upload_id, path = %left.display(), "a failed upload's staged file could not be removed; it stays counted until the reclaim pass removes it");
                    if let Some(reservation) = reservation.take() {
                        let bytes = reservation.bytes();
                        reservation.commit(upload_id, bytes, left);
                    }
                }
            }
        }
        drop(reservation);
        drop(permit);
    }

    async fn write_and_commit(
        &self,
        file: &mut StagingFile,
        reservation: &mut Option<Reservation>,
        mut body: UploadStream,
        upload_id: Uuid,
    ) -> Result<StagedUpload, Failure> {
        let account_id = self.request.account_id;
        let cap = self.cap;

        // The stall bound: from the last bytes written, the next ones must be
        // read and written within `stall`, wherever the wait is. Creating
        // the file is the first step under it.
        let mut size = 0_u64;
        let mut progress = tokio::time::Instant::now();
        match file.create(progress + self.stall).await {
            Ok(()) => progress = tokio::time::Instant::now(),
            Err(WriteError::Stalled) => return Err(self.stalled(size).into()),
            Err(WriteError::Io(err)) => return Err(internal(err).into()),
        }
        loop {
            let deadline = progress + self.stall;
            let chunk = match tokio::time::timeout_at(deadline, body.next()).await {
                Err(_) => return Err(self.stalled(size).into()),
                Ok(None) => break,
                Ok(Some(Err(err))) => return Err(StageUploadError::Invalid(err.to_string()).into()),
                Ok(Some(Ok(chunk))) => chunk,
            };
            if chunk.is_empty() {
                // Not progress, and a stream of them must not outrun the
                // clock: `timeout_at` polls the body first, so one that is
                // always ready never times out by itself.
                if tokio::time::Instant::now() >= deadline {
                    return Err(self.stalled(size).into());
                }
                continue;
            }
            size = size
                .checked_add(chunk.len() as u64)
                .filter(|size| *size <= cap)
                .ok_or(StageUploadError::TooLarge { cap })?;
            if let Some(reservation) = reservation.as_mut() {
                reservation
                    .grow_to(size)
                    .map_err(|err| budget_refusal(&self.budget, account_id, size, err))?;
            }
            match file.write(chunk, deadline).await {
                Ok(()) => progress = tokio::time::Instant::now(),
                Err(WriteError::Stalled) => return Err(self.stalled(size).into()),
                Err(WriteError::Io(err)) => return Err(internal(err).into()),
            }
        }

        // Finalisation has its own deadline: flush the file and its directory
        // entry to disk, then record the row.
        let deadline = tokio::time::Instant::now() + self.finalize;
        match file.finalize(deadline).await {
            Ok(()) => {}
            Err(WriteError::Stalled) => return Err(self.finalize_timed_out(size).into()),
            Err(WriteError::Io(err)) => return Err(internal(err).into()),
        }
        let path = final_path_to_string(&file.final_path)?;
        let expires_at = Utc::now()
            + TimeDelta::from_std(self.ttl)
                .map_err(|err| StageUploadError::Internal(err.to_string()))?;
        let size_bytes = i64::try_from(size).map_err(|_| StageUploadError::TooLarge { cap })?;
        let kind = match self.request.kind {
            axon_api::MediaUploadKindDto::Image => MediaUploadKind::Image,
            axon_api::MediaUploadKindDto::File => MediaUploadKind::File,
            axon_api::MediaUploadKindDto::Video => MediaUploadKind::Video,
            axon_api::MediaUploadKindDto::Audio => MediaUploadKind::Audio,
        };
        // Its own task, so a deadline never cancels an insert halfway: the
        // job waits for one that runs late and removes its row.
        let store = self.store.clone();
        let filename = self.request.filename.clone();
        let content_type = self.request.content_type.clone();
        let generated = self.generated;
        let mut insert: RowInsert = tokio::spawn(async move {
            let metadata = NewMediaUpload {
                upload_id,
                account_id,
                kind,
                filename: &filename,
                content_type: content_type.as_deref(),
                size_bytes,
                path: &path,
                expires_at,
            };
            if generated {
                store
                    .insert_generated_preview_upload(&metadata, 160, 64 * 1024 * 1024)
                    .await
            } else {
                store.insert_media_upload(&metadata).await.map(Some)
            }
        });
        let row = match tokio::time::timeout_at(deadline, &mut insert).await {
            Err(_) => {
                return Err(Failure {
                    error: self.finalize_timed_out(size),
                    late_insert: Some(insert),
                })
            }
            Ok(Err(err)) => return Err(internal(err).into()),
            Ok(Ok(Err(err))) => return Err(internal(err).into()),
            Ok(Ok(Ok(None))) => return Err(StageUploadError::Capacity.into()),
            Ok(Ok(Ok(Some(row)))) => row,
        };
        file.keep();
        if let Some(reservation) = reservation.take() {
            reservation.commit(upload_id, size, file.final_path.clone());
        }
        Ok(StagedUpload {
            upload_id: row.upload_id,
            kind: self.request.kind,
            filename: row.filename,
            content_type: row.content_type,
            size_bytes: row.size_bytes as u64,
            expires_at: row.expires_at.to_rfc3339(),
        })
    }

    fn stalled(&self, received: u64) -> StageUploadError {
        tracing::warn!(
            account_id = %self.request.account_id,
            received_bytes = received,
            stall_timeout_secs = self.stall.as_secs(),
            "stage_upload stalled: no body bytes reached the staging file in time"
        );
        StageUploadError::Timeout(format!(
            "upload stalled: no data for {}s",
            self.stall.as_secs()
        ))
    }

    fn finalize_timed_out(&self, size: u64) -> StageUploadError {
        tracing::warn!(
            account_id = %self.request.account_id,
            size_bytes = size,
            timeout_secs = self.finalize.as_secs(),
            "stage_upload timed out finalising the staged file"
        );
        StageUploadError::Timeout(format!(
            "upload finalisation timed out after {}s",
            self.finalize.as_secs()
        ))
    }
}

/// Why a [`StagingFile`] operation failed.
enum WriteError {
    /// Its deadline passed first. The operation may still be running.
    Stalled,
    Io(std::io::Error),
}

/// A staged upload's file, written on the blocking pool.
///
/// A blocking write cannot be cancelled, so one that outlives its deadline
/// is kept in `inflight`, and [`abort`](Self::abort) waits for it before
/// removing the file.
struct StagingFile {
    root: PathBuf,
    dir: PathBuf,
    tmp_path: PathBuf,
    final_path: PathBuf,
    file: Arc<std::sync::Mutex<Option<std::fs::File>>>,
    inflight: Option<JoinHandle<std::io::Result<()>>>,
    /// Removes the file if the task panics.
    cleanup: CleanupFileGuard,
}

impl StagingFile {
    fn new(root: &Path, account_id: Uuid, upload_id: Uuid) -> Self {
        let dir = root.join(account_id.to_string());
        let tmp_path = dir.join(format!(".{upload_id}.tmp"));
        Self {
            root: root.to_owned(),
            final_path: dir.join(upload_id.to_string()),
            cleanup: CleanupFileGuard::new(tmp_path.clone()),
            dir,
            tmp_path,
            file: Arc::new(std::sync::Mutex::new(None)),
            inflight: None,
        }
    }

    fn handle(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        self.file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Create the account's directory if needed, durably, and the temporary
    /// file, by `deadline`. Like a write, a create that runs late is waited
    /// for by [`abort`](Self::abort) before the file is removed.
    async fn create(&mut self, deadline: tokio::time::Instant) -> Result<(), WriteError> {
        let (root, dir, tmp_path) = (self.root.clone(), self.dir.clone(), self.tmp_path.clone());
        let handle = Arc::clone(&self.file);
        self.run_until(deadline, move || {
            std::fs::create_dir_all(&root)?;
            match std::fs::create_dir(&dir) {
                Ok(()) => sync_dir(&root)?,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            *handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(file);
            Ok(())
        })
        .await
    }

    /// Run `op` on the blocking pool until `deadline`, keeping it in
    /// `inflight` if it is still running then.
    async fn run_until(
        &mut self,
        deadline: tokio::time::Instant,
        op: impl FnOnce() -> std::io::Result<()> + Send + 'static,
    ) -> Result<(), WriteError> {
        let running = self.inflight.insert(tokio::task::spawn_blocking(op));
        let finished = tokio::time::timeout_at(deadline, running)
            .await
            .map_err(|_| WriteError::Stalled)?;
        self.inflight = None;
        finished
            .map_err(|err| WriteError::Io(std::io::Error::other(err)))?
            .map_err(WriteError::Io)
    }

    async fn write(
        &mut self,
        chunk: bytes::Bytes,
        deadline: tokio::time::Instant,
    ) -> Result<(), WriteError> {
        let file = Arc::clone(&self.file);
        self.run_until(deadline, move || {
            use std::io::Write;
            let mut file = file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            file.as_mut()
                .ok_or_else(|| std::io::Error::other("staging file is closed"))?
                .write_all(&chunk)
        })
        .await
    }

    /// Flush the file, move it to its final name, and flush the directory
    /// entry, so the file is durable before its row commits (ADR 0143
    /// section 6).
    async fn finalize(&mut self, deadline: tokio::time::Instant) -> Result<(), WriteError> {
        let file = Arc::clone(&self.file);
        let (dir, tmp_path, final_path) = (
            self.dir.clone(),
            self.tmp_path.clone(),
            self.final_path.clone(),
        );
        self.run_until(deadline, move || {
            let file = file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .ok_or_else(|| std::io::Error::other("staging file is closed"))?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp_path, &final_path)?;
            sync_dir(&dir)
        })
        .await?;
        self.cleanup.move_to(self.final_path.clone());
        Ok(())
    }

    /// The row committed: the file stays.
    fn keep(&mut self) {
        self.cleanup.disarm();
    }

    /// Wait for any operation still running, close the file, and remove it
    /// under either name. Returns the path of a file that could not be
    /// removed, so its bytes can stay counted.
    async fn abort(&mut self) -> Option<PathBuf> {
        if let Some(running) = self.inflight.take() {
            let _ = running.await;
        }
        drop(self.handle().take());
        let tmp_gone = remove_file_if_exists(&self.tmp_path).await;
        let final_gone = remove_file_if_exists(&self.final_path).await;
        self.cleanup.disarm();
        if !tmp_gone {
            Some(self.tmp_path.clone())
        } else if !final_gone {
            Some(self.final_path.clone())
        } else {
            None
        }
    }
}

/// Flush a directory's entries, where the platform supports it: Unix syncs
/// an open directory, Windows cannot open one this way.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn final_path_to_string(path: &Path) -> Result<String, StageUploadError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| StageUploadError::Internal("upload path is not valid UTF-8".to_owned()))
}

fn internal(err: impl std::fmt::Display) -> StageUploadError {
    StageUploadError::Internal(err.to_string())
}

struct CleanupFileGuard {
    path: PathBuf,
    armed: bool,
}

impl CleanupFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn move_to(&mut self, path: PathBuf) {
        self.path = path;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CleanupFileGuard {
    fn drop(&mut self) {
        if self.armed {
            schedule_remove_file(self.path.clone());
        }
    }
}

fn schedule_remove_file(path: PathBuf) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let _cleanup = handle.spawn_blocking(move || remove_file_if_exists_sync(&path));
        }
        Err(_) => {
            let _cleanup = std::thread::spawn(move || remove_file_if_exists_sync(&path));
        }
    };
}

fn remove_file_if_exists_sync(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "staged upload cleanup failed")
        }
    }
}

/// Remove `path`, and say whether it is gone: removed now or already
/// missing. A file that is still there stays counted against the staging
/// budget.
async fn remove_file_if_exists(path: &Path) -> bool {
    match tokio::fs::remove_file(path).await {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "staged upload cleanup failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    fn preview_png() -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn preview_upload(bytes: Vec<u8>) -> axon_api::ClaimedUpload {
        axon_api::ClaimedUpload {
            upload_id: uuid::Uuid::new_v4(),
            kind: axon_api::MediaUploadKindDto::Image,
            filename: "preview.png".into(),
            content_type: Some("image/png".into()),
            size_bytes: bytes.len() as u64,
            bytes,
        }
    }

    #[test]
    fn preview_decoder_normalizes_case_parameters_and_jpeg_aliases() {
        for (format, canonical, declarations) in [
            (
                image::ImageFormat::Png,
                "image/png",
                vec!["IMAGE/PNG", "image/PNG; charset=binary"],
            ),
            (
                image::ImageFormat::Jpeg,
                "image/jpeg",
                vec!["image/JPEG", "image/jpg", "IMAGE/JPG; x=test"],
            ),
            (image::ImageFormat::WebP, "image/webp", vec!["IMAGE/WEBP"]),
        ] {
            let mut out = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(2, 2)
                .write_to(&mut out, format)
                .unwrap();
            for declared in declarations {
                let mut upload = preview_upload(out.get_ref().clone());
                upload.content_type = Some(declared.into());
                assert_eq!(
                    super::validate_preview_image(upload).unwrap().mimetype,
                    canonical
                );
            }
        }
    }

    #[test]
    fn preview_decoder_checks_type_integrity_and_pixel_and_byte_budgets() {
        let image = super::validate_preview_image(preview_upload(preview_png())).unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        assert_eq!(image.mimetype, "image/png");
        let mut bad = preview_upload(preview_png());
        bad.content_type = Some("image/jpeg".into());
        assert!(super::validate_preview_image(bad).is_err());
        assert!(
            super::validate_preview_image(preview_upload(b"<svg onload='x'>".to_vec())).is_err()
        );
        assert!(
            super::validate_preview_image(preview_upload(vec![0; 2 * 1024 * 1024 + 1])).is_err()
        );
        let mut large = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_luma8(2001, 2000)
            .write_to(&mut large, image::ImageFormat::Png)
            .unwrap();
        assert!(super::validate_preview_image(preview_upload(large.into_inner())).is_err());
        let mut truncated = preview_png();
        truncated.truncate(40);
        assert!(super::validate_preview_image(preview_upload(truncated)).is_err());
    }

    fn encoded(format: image::ImageFormat, width: u32, height: u32) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, height)
            .write_to(&mut out, format)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn a_pack_image_is_recognized_and_measured_by_its_bytes() {
        use image::ImageFormat;
        for (format, mimetype) in [
            (ImageFormat::Png, "image/png"),
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::Gif, "image/gif"),
            (ImageFormat::WebP, "image/webp"),
        ] {
            let bytes = encoded(format, 5, 3);
            let image = super::check_pack_image(bytes.clone()).unwrap();
            assert_eq!(
                (image.mimetype, image.width, image.height),
                (mimetype, 5, 3)
            );
            assert_eq!(image.bytes, bytes, "the file is kept as it is");
        }
        let widest = encoded(ImageFormat::Png, 16_384, 1);
        assert_eq!(super::check_pack_image(widest).unwrap().width, 16_384);
        for (what, bytes) in [
            ("too wide", encoded(ImageFormat::Png, 16_385, 1)),
            ("another format", b"BM\x3a\0\0\0\0\0\0\0\x36\0\0\0".to_vec()),
            ("SVG", b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec()),
            ("cut short", encoded(ImageFormat::Png, 2, 2)[..20].to_vec()),
            ("empty", Vec::new()),
        ] {
            let refused = super::check_pack_image(bytes);
            assert!(
                matches!(refused, Err(axon_api::StageUploadError::Invalid(_))),
                "{what}"
            );
        }
    }

    /// A phone's portrait photo is stored on its side, and is shown upright.
    #[test]
    fn a_turned_pack_image_is_measured_as_shown() {
        let image = super::check_pack_image(sideways_jpeg()).unwrap();
        assert_eq!((image.width, image.height), (20, 40));
    }

    /// The declared kind and type do not matter, and a refused image can be
    /// discarded or used for something else.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_pack_image_claim_releases_what_it_refuses() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = uploads(store.clone(), dir.path().into());
        let stage = |bytes: Vec<u8>| {
            let request = axon_api::StageUploadRequest {
                account_id,
                kind: axon_api::MediaUploadKindDto::File,
                filename: "wave".into(),
                content_type: Some("text/plain".into()),
                declared_bytes: None,
            };
            let body = Box::pin(futures_util::stream::once(async { Ok(bytes.into()) }));
            service.stage_upload(request, body)
        };
        let good = stage(preview_png()).await.unwrap().upload_id;
        let image = service.claim_pack_image(account_id, good).await.unwrap();
        assert_eq!((image.mimetype, image.width), ("image/png", 2));
        assert!(service.claim_pack_image(account_id, good).await.is_err());

        let mut oversized = preview_png();
        oversized.resize(axon_api::MAX_PACK_IMAGE_BYTES as usize + 1, 0);
        for (bytes, too_large) in [(b"not an image".to_vec(), false), (oversized, true)] {
            let upload = stage(bytes).await.unwrap().upload_id;
            let err = service
                .claim_pack_image(account_id, upload)
                .await
                .unwrap_err();
            assert_eq!(
                matches!(err, axon_api::StageUploadError::TooLarge { .. }),
                too_large,
                "{err:?}"
            );
            service.claim_upload(account_id, upload).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn preview_claim_checks_account_and_releases_rejected_images() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let owner = test_account(&store).await;
        let other = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = uploads(store.clone(), dir.path().into());
        let request = axon_api::StageUploadRequest {
            account_id: owner,
            kind: axon_api::MediaUploadKindDto::Image,
            filename: "preview.png".into(),
            content_type: Some("image/png".into()),
            declared_bytes: None,
        };
        let upload = service
            .stage_upload(
                request,
                Box::pin(futures_util::stream::once(async {
                    Ok(preview_png().into())
                })),
            )
            .await
            .unwrap();
        assert!(service
            .claim_preview_upload(other, upload.upload_id)
            .await
            .is_err());
        let image = service
            .claim_preview_upload(owner, upload.upload_id)
            .await
            .unwrap();
        assert_eq!((image.width, image.height), (2, 2));
        service
            .release_upload(owner, upload.upload_id)
            .await
            .unwrap();
        // Actual bytes are capped even when stale/tampered DB metadata says small.
        let row = store
            .get_media_upload(owner, upload.upload_id)
            .await
            .unwrap()
            .unwrap();
        tokio::fs::write(&row.path, vec![0; 2 * 1024 * 1024 + 1])
            .await
            .unwrap();
        assert!(service
            .claim_preview_upload(owner, upload.upload_id)
            .await
            .is_err());
        assert_eq!(
            store
                .get_media_upload(owner, upload.upload_id)
                .await
                .unwrap()
                .unwrap()
                .state,
            axon_store::MediaUploadState::Staged
        );
    }
    /// A 40 × 20 JPEG whose EXIF says to turn it 90° clockwise (orientation
    /// 6), so it is shown 20 × 40.
    fn sideways_jpeg() -> Vec<u8> {
        use image::ImageEncoder;
        // A little-endian TIFF header and one IFD entry: 0x0112, SHORT, 6.
        let exif = vec![
            0x49, 0x49, 42, 0, 8, 0, 0, 0, // header, IFD at 8
            1, 0, // one entry
            0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, // orientation = 6
            0, 0, 0, 0, // no next IFD
        ];
        let mut out = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut out);
        encoder.set_exif_metadata(exif).unwrap();
        let pixels = image::RgbImage::from_pixel(40, 20, image::Rgb([200, 10, 10]));
        encoder
            .write_image(&pixels, 40, 20, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    async fn stage_image(
        service: &super::FilesystemStagedUploads,
        account_id: Uuid,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Uuid {
        use axon_api::StagedUploadService;
        let request = axon_api::StageUploadRequest {
            account_id,
            kind: axon_api::MediaUploadKindDto::Image,
            filename: "thumb".into(),
            content_type: Some(content_type.into()),
            declared_bytes: None,
        };
        service
            .stage_upload(
                request,
                Box::pin(futures_util::stream::once(async { Ok(bytes.into()) })),
            )
            .await
            .unwrap()
            .upload_id
    }

    /// ADR 0142 section 4: a client thumbnail is claimed before anything
    /// else, normalised (upright, re-encoded, no EXIF), released when it is
    /// invalid, and kept claimed but skipped when the decoder pool is busy.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn send_thumbnail_claim_normalises_releases_invalid_and_skips_when_busy() {
        use axon_api::{SendThumbnail, StagedUploadService};
        use axon_store::MediaUploadState;
        let store = connect_store().await;
        let owner = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = uploads(store.clone(), dir.path().into());
        let state = |id| {
            let store = store.clone();
            async move {
                store
                    .get_media_upload(owner, id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state
            }
        };
        let budget = Duration::from_secs(5);

        let id = stage_image(&service, owner, "image/jpeg", sideways_jpeg()).await;
        let SendThumbnail::Ready(thumbnail) = service
            .claim_send_thumbnail(owner, id, budget)
            .await
            .unwrap()
        else {
            panic!("an idle decoder should finish within the budget");
        };
        assert_eq!(thumbnail.mimetype, "image/jpeg");
        assert_eq!(
            (thumbnail.width, thumbnail.height),
            (20, 40),
            "turned upright"
        );
        let decoded = image::load_from_memory(&thumbnail.bytes).unwrap();
        assert_eq!(
            (decoded.width(), decoded.height()),
            (20, 40),
            "the published bytes are the upright ones"
        );
        let mut decoder =
            image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(&thumbnail.bytes)).unwrap();
        assert_eq!(
            image::ImageDecoder::exif_metadata(&mut decoder).unwrap(),
            None,
            "no EXIF survives"
        );
        assert_eq!(
            state(id).await,
            MediaUploadState::Sending,
            "the caller settles it"
        );

        // A type that does not match the bytes fails validation and is released.
        let id = stage_image(&service, owner, "image/png", sideways_jpeg()).await;
        assert!(matches!(
            service.claim_send_thumbnail(owner, id, budget).await,
            Err(StageUploadError::Invalid(_))
        ));
        assert_eq!(state(id).await, MediaUploadState::Staged);

        // With every decoder permit taken, the claim holds and the work is
        // skipped once the budget runs out.
        let id = stage_image(&service, owner, "image/png", preview_png()).await;
        let held = service
            .concurrent_uploads
            .clone()
            .acquire_many_owned(service.concurrent_uploads_total as u32)
            .await
            .unwrap();
        assert_eq!(
            service
                .claim_send_thumbnail(owner, id, Duration::from_millis(50))
                .await
                .unwrap(),
            SendThumbnail::Skipped("decoder_busy")
        );
        assert_eq!(state(id).await, MediaUploadState::Sending);
        drop(held);

        // Someone else's upload cannot be claimed at all.
        let other = test_account(&store).await;
        let id = stage_image(&service, owner, "image/png", preview_png()).await;
        assert!(matches!(
            service.claim_send_thumbnail(other, id, budget).await,
            Err(StageUploadError::NotFound(_))
        ));
        assert_eq!(state(id).await, MediaUploadState::Staged);

        // A closed decoder pool (shutdown) is an `Err`, so the claim it had
        // already made is released, not left `sending` for nobody to settle.
        service.concurrent_uploads.close();
        assert!(matches!(
            service.claim_send_thumbnail(owner, id, budget).await,
            Err(StageUploadError::Internal(_))
        ));
        assert_eq!(state(id).await, MediaUploadState::Staged);
        store.delete_account_row(owner).await.unwrap();
        store.delete_account_row(other).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn preview_recovery_is_bounded_account_owned_nonconsuming_and_expiring() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let owner = test_account(&store).await;
        let other = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = uploads(store.clone(), dir.path().into());
        let staged = service
            .stage_upload(
                axon_api::StageUploadRequest {
                    account_id: owner,
                    kind: axon_api::MediaUploadKindDto::Image,
                    filename: "preview.png".into(),
                    content_type: Some("image/png".into()),
                    declared_bytes: None,
                },
                Box::pin(futures_util::stream::once(async {
                    Ok(preview_png().into())
                })),
            )
            .await
            .unwrap();
        assert!(matches!(
            service.read_preview_upload(other, staged.upload_id).await,
            Err(axon_api::StageUploadError::NotFound(_))
        ));
        for _ in 0..2 {
            let image = service
                .read_preview_upload(owner, staged.upload_id)
                .await
                .unwrap();
            assert_eq!(image.bytes, preview_png());
            assert_eq!((image.width, image.height), (2, 2));
        }
        // A missing/truncated local copy has the same recovery wire category.
        let original = store
            .get_media_upload(owner, staged.upload_id)
            .await
            .unwrap()
            .unwrap();
        tokio::fs::write(&original.path, b"short").await.unwrap();
        assert!(matches!(
            service.read_preview_upload(owner, staged.upload_id).await,
            Err(StageUploadError::NotFound(_))
        ));
        tokio::fs::write(&original.path, preview_png())
            .await
            .unwrap();
        // Recovery has its own admission pool; ordinary uploads/claims continue.
        let occupied = service
            .concurrent_uploads
            .clone()
            .acquire_many_owned(service.concurrent_uploads_total as u32)
            .await
            .unwrap();
        assert!(tokio::time::timeout(
            Duration::from_secs(1),
            service.read_preview_upload(owner, staged.upload_id)
        )
        .await
        .unwrap()
        .is_ok());
        drop(occupied);
        // Recovery does not claim, extend TTL, or consume the eventual send.
        let row = store
            .get_media_upload(owner, staged.upload_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, axon_store::MediaUploadState::Staged);
        assert_eq!(row.expires_at.to_rfc3339(), staged.expires_at);
        service
            .claim_preview_upload(owner, staged.upload_id)
            .await
            .unwrap();
        assert!(matches!(
            service.read_preview_upload(owner, staged.upload_id).await,
            Err(axon_api::StageUploadError::NotFound(_))
        ));
        service
            .release_upload(owner, staged.upload_id)
            .await
            .unwrap();
        sqlx_core::query::query("UPDATE media_uploads SET expires_at = now() - interval '1 second' WHERE upload_id = $1").bind(staged.upload_id).execute(store.pool()).await.unwrap();
        assert!(matches!(
            service.read_preview_upload(owner, staged.upload_id).await,
            Err(axon_api::StageUploadError::NotFound(_))
        ));
        // The sweeper may already have removed the row: identical public error.
        service.sweep_expired().await;
        assert!(matches!(
            service.read_preview_upload(owner, staged.upload_id).await,
            Err(axon_api::StageUploadError::NotFound(_))
        ));
        store.delete_account_row(owner).await.unwrap();
        store.delete_account_row(other).await.unwrap();
    }
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use uuid::Uuid;

    use super::{CleanupFileGuard, StageUploadError};

    #[tokio::test]
    async fn cleanup_guard_removes_armed_file_on_drop() {
        let path = std::env::temp_dir().join(format!("axon-upload-guard-{}", Uuid::new_v4()));
        std::fs::File::create(&path)
            .expect("create temp")
            .write_all(b"partial")
            .expect("write temp");

        {
            let _guard = CleanupFileGuard::new(path.clone());
        }

        wait_for_removal(&path).await;
        assert!(!path.exists(), "armed guard removes partial staged file");
    }

    #[test]
    fn cleanup_guard_disarm_keeps_file() {
        let path = std::env::temp_dir().join(format!("axon-upload-guard-{}", Uuid::new_v4()));
        std::fs::File::create(&path)
            .expect("create temp")
            .write_all(b"complete")
            .expect("write temp");

        {
            let mut guard = CleanupFileGuard::new(path.clone());
            guard.disarm();
        }

        assert!(path.exists(), "disarmed guard leaves committed file");
        std::fs::remove_file(&path).expect("cleanup temp");
    }

    async fn wait_for_removal(path: &Path) {
        for _ in 0..20 {
            if !path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn connect_store() -> axon_store::Store {
        let url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
        axon_store::Store::connect(&url, 5)
            .await
            .expect("connect + migrate")
    }

    async fn test_account(store: &axon_store::Store) -> Uuid {
        let user = format!("@upload-reconcile-{}:localhost", Uuid::new_v4());
        store
            .upsert_account(&user, "https://hs.example.org")
            .await
            .expect("account")
            .account_id
    }

    fn uploads(store: axon_store::Store, root: PathBuf) -> super::FilesystemStagedUploads {
        super::FilesystemStagedUploads::new(
            store,
            &axon_core::MediaConfig {
                uploads_dir: root,
                ..axon_core::MediaConfig::default()
            },
        )
        .expect("configure staged uploads")
    }

    /// The M15c boot reconcile (GH #286) resets a `sending` row left wedged by
    /// a crash back to `staged`, so it becomes claimable/deletable again
    /// instead of being permanently stuck.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reconcile_boot_resets_wedged_sending_rows() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let root = std::env::temp_dir().join(format!("axon-uploads-reconcile-{}", Uuid::new_v4()));
        let uploads = uploads(store.clone(), root.clone());

        let account_dir = root.join(account_id.to_string());
        tokio::fs::create_dir_all(&account_dir).await.unwrap();
        let upload_id = Uuid::new_v4();
        let path = account_dir.join(upload_id.to_string());
        tokio::fs::write(&path, b"file bytes").await.unwrap();
        store
            .insert_media_upload(&axon_store::NewMediaUpload {
                upload_id,
                account_id,
                kind: axon_store::MediaUploadKind::File,
                filename: "file.bin",
                content_type: None,
                size_bytes: 10,
                path: path.to_str().unwrap(),
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            })
            .await
            .expect("insert upload");
        store
            .claim_staged_media_upload(account_id, upload_id)
            .await
            .expect("claim upload")
            .expect("claimed row");

        uploads.reconcile_boot().await;

        let row = store
            .get_media_upload(account_id, upload_id)
            .await
            .expect("get upload")
            .expect("row still present");
        assert_eq!(row.state, axon_store::MediaUploadState::Staged);
        assert!(path.exists(), "the claimed row's file is untouched");

        store.delete_account_row(account_id).await.expect("cleanup");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The M15c orphan-file scan (GH #286) removes a staged-upload file with
    /// no matching row in any state — including a `.{uuid}.tmp` partial write
    /// left behind by a hard crash mid-`stage_upload` — while leaving a file
    /// whose row still exists (even mid-`sending`) untouched.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reconcile_boot_prunes_orphan_files_only() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let root = std::env::temp_dir().join(format!("axon-uploads-orphan-{}", Uuid::new_v4()));
        let uploads = uploads(store.clone(), root.clone());

        let account_dir = root.join(account_id.to_string());
        tokio::fs::create_dir_all(&account_dir).await.unwrap();

        // A live row's file — must survive.
        let live_id = Uuid::new_v4();
        let live_path = account_dir.join(live_id.to_string());
        tokio::fs::write(&live_path, b"live").await.unwrap();
        store
            .insert_media_upload(&axon_store::NewMediaUpload {
                upload_id: live_id,
                account_id,
                kind: axon_store::MediaUploadKind::File,
                filename: "live.bin",
                content_type: None,
                size_bytes: 4,
                path: live_path.to_str().unwrap(),
                expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            })
            .await
            .expect("insert live upload");

        // A finalized file with no row at all (e.g. a hard crash after the
        // rename but before the row insert landed) — pruned.
        let orphan_id = Uuid::new_v4();
        let orphan_path = account_dir.join(orphan_id.to_string());
        tokio::fs::write(&orphan_path, b"orphan").await.unwrap();

        // A partial write left by a hard crash before the row was ever inserted — pruned.
        let tmp_path = account_dir.join(format!(".{}.tmp", Uuid::new_v4()));
        tokio::fs::write(&tmp_path, b"partial").await.unwrap();

        // A non-uuid stray file — untouched.
        let stray_path = account_dir.join("not-a-uuid.txt");
        tokio::fs::write(&stray_path, b"keep me").await.unwrap();

        uploads.reconcile_boot().await;

        assert!(live_path.exists(), "live row's file kept");
        assert!(!orphan_path.exists(), "row-less file pruned");
        assert!(!tmp_path.exists(), "orphaned partial write pruned");
        assert!(stray_path.exists(), "non-uuid file untouched");

        store.delete_account_row(account_id).await.expect("cleanup");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The orphan-file scan also reclaims an account dir once pruning empties
    /// it out (e.g. a long-deleted account whose row, and so every upload row
    /// under it, cascaded away) — otherwise it would sit there forever, since
    /// nothing else ever removes it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn reconcile_boot_prunes_emptied_account_dir() {
        let store = connect_store().await;
        // Not inserted as a real account row — stands in for a long-deleted
        // account whose row (and cascaded upload rows) are already gone.
        let account_id = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("axon-uploads-emptydir-{}", Uuid::new_v4()));
        let uploads = uploads(store.clone(), root.clone());

        let account_dir = root.join(account_id.to_string());
        tokio::fs::create_dir_all(&account_dir).await.unwrap();
        let orphan_path = account_dir.join(Uuid::new_v4().to_string());
        tokio::fs::write(&orphan_path, b"orphan").await.unwrap();

        uploads.reconcile_boot().await;

        assert!(
            !account_dir.exists(),
            "emptied account dir reclaimed, not left behind"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The M15c periodic sweep (GH #286) deletes an expired `staged` row and
    /// unlinks its file, but leaves an expired-but-`sending` row (an
    /// in-flight send whose original TTL happened to lapse) fully alone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn sweep_expired_deletes_expired_staged_rows_only() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let root = std::env::temp_dir().join(format!("axon-uploads-sweep-{}", Uuid::new_v4()));
        let uploads = uploads(store.clone(), root.clone());

        let account_dir = root.join(account_id.to_string());
        tokio::fs::create_dir_all(&account_dir).await.unwrap();

        let expired_id = Uuid::new_v4();
        let expired_path = account_dir.join(expired_id.to_string());
        tokio::fs::write(&expired_path, b"expired").await.unwrap();
        store
            .insert_media_upload(&axon_store::NewMediaUpload {
                upload_id: expired_id,
                account_id,
                kind: axon_store::MediaUploadKind::File,
                filename: "expired.bin",
                content_type: None,
                size_bytes: 7,
                path: expired_path.to_str().unwrap(),
                expires_at: chrono::Utc::now() - chrono::Duration::minutes(1),
            })
            .await
            .expect("insert expired upload");

        // An in-flight send whose original TTL has since lapsed (like a slow
        // real-world send outliving its `expires_at`). Set directly via a raw
        // UPDATE rather than `claim_staged_media_upload` + sleep — claiming
        // requires `expires_at > now()`, so racing the row's own expiry
        // against a sleep would make this test flaky under load; the store
        // test for the same behavior (`delete_expired_media_uploads_prunes_staged_but_spares_sending`)
        // uses the same raw-UPDATE approach.
        let sending_id = Uuid::new_v4();
        let sending_path = account_dir.join(sending_id.to_string());
        tokio::fs::write(&sending_path, b"sending").await.unwrap();
        store
            .insert_media_upload(&axon_store::NewMediaUpload {
                upload_id: sending_id,
                account_id,
                kind: axon_store::MediaUploadKind::File,
                filename: "sending.bin",
                content_type: None,
                size_bytes: 7,
                path: sending_path.to_str().unwrap(),
                expires_at: chrono::Utc::now() - chrono::Duration::minutes(1),
            })
            .await
            .expect("insert sending upload");
        sqlx_core::query::query(
            "UPDATE media_uploads SET state = 'sending' WHERE account_id = $1 AND upload_id = $2",
        )
        .bind(account_id)
        .bind(sending_id)
        .execute(store.pool())
        .await
        .expect("mark sending");

        uploads.sweep_expired().await;

        assert!(
            store
                .get_media_upload(account_id, expired_id)
                .await
                .expect("get expired")
                .is_none(),
            "expired staged row deleted"
        );
        assert!(!expired_path.exists(), "expired staged row's file unlinked");
        assert!(
            store
                .get_media_upload(account_id, sending_id)
                .await
                .expect("get sending")
                .is_some(),
            "expired-but-sending row survives"
        );
        assert!(sending_path.exists(), "sending row's file untouched");

        store.delete_account_row(account_id).await.expect("cleanup");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A provider whose answer a test sets: `None` advertises no limit.
    #[derive(Default)]
    struct FixedLimit(std::sync::Mutex<Option<axon_api::UploadLimit>>);

    impl FixedLimit {
        fn set(&self, local: u64, homeserver: Option<u64>) {
            *self.0.lock().unwrap() = Some(axon_api::UploadLimit::effective(local, homeserver));
        }
    }

    impl axon_api::UploadLimitProvider for FixedLimit {
        fn upload_limit(&self, _account_id: Uuid) -> Option<axon_api::UploadLimit> {
            *self.0.lock().unwrap()
        }
    }

    fn limited_uploads(
        store: axon_store::Store,
        root: PathBuf,
        local_max: u64,
    ) -> (super::FilesystemStagedUploads, std::sync::Arc<FixedLimit>) {
        let limit = std::sync::Arc::new(FixedLimit::default());
        let service = super::FilesystemStagedUploads::new(
            store,
            &axon_core::MediaConfig {
                uploads_dir: root,
                max_upload_bytes: local_max,
                max_concurrent_uploads: 1,
                // The budget is not under test here, and other tests' rows
                // count against it.
                max_staged_upload_bytes: Some(u64::MAX),
                ..axon_core::MediaConfig::default()
            },
        )
        .expect("configure staged uploads")
        .with_upload_limits(limit.clone());
        (service, limit)
    }

    /// Stage `chunks` as one body that declares `declared` as its length.
    async fn stage_body(
        service: &super::FilesystemStagedUploads,
        account_id: Uuid,
        declared: Option<u64>,
        chunks: Vec<&'static [u8]>,
    ) -> Result<axon_api::StagedUpload, StageUploadError> {
        use axon_api::StagedUploadService;
        service
            .stage_upload(
                axon_api::StageUploadRequest {
                    account_id,
                    kind: axon_api::MediaUploadKindDto::File,
                    filename: "file.bin".into(),
                    content_type: None,
                    declared_bytes: declared,
                },
                Box::pin(futures_util::stream::iter(
                    chunks
                        .into_iter()
                        .map(|chunk| Ok(bytes::Bytes::from_static(chunk))),
                )),
            )
            .await
    }

    fn assert_too_large<T: std::fmt::Debug>(result: Result<T, StageUploadError>, cap: u64) {
        match result {
            Err(StageUploadError::TooLarge { cap: got }) => assert_eq!(got, cap),
            other => panic!("expected TooLarge {{ cap: {cap} }}, got {other:?}"),
        }
    }

    /// The account's staged files, ignoring in-progress temporaries.
    /// How many files the account's staging directory holds once the refused
    /// bodies' temp files are gone. Their removal runs on the blocking pool
    /// after the refusal returns, so wait up to a second for it.
    async fn staged_files(root: &Path, account_id: Uuid) -> usize {
        let names = || -> Vec<String> {
            std::fs::read_dir(root.join(account_id.to_string()))
                .map(|dir| {
                    dir.filter_map(Result::ok)
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        for _ in 0..100 {
            if !names().iter().any(|name| name.ends_with(".tmp")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        names().len()
    }

    /// ADR 0143 section 6: staging refuses above the effective limit, which
    /// is whichever of Axon's cap and the homeserver's is lower, and falls
    /// back to Axon's own cap when the homeserver's is unknown or no limit
    /// is advertised.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn staging_refuses_above_the_effective_limit() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let (service, limit) = limited_uploads(store.clone(), dir.path().into(), 8);

        // No limit advertised: Axon's own cap.
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"123456789"]).await,
            8,
        );
        stage_body(&service, account_id, None, vec![b"12345678"])
            .await
            .expect("exactly Axon's cap");

        // The homeserver's limit is lower.
        limit.set(8, Some(4));
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"12345"]).await,
            4,
        );
        stage_body(&service, account_id, None, vec![b"1234"])
            .await
            .expect("exactly the homeserver's limit");

        // Axon's cap is lower.
        limit.set(8, Some(1024));
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"123456789"]).await,
            8,
        );

        // The homeserver did not answer.
        limit.set(8, None);
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"123456789"]).await,
            8,
        );
        stage_body(&service, account_id, None, vec![b"12345678"])
            .await
            .expect("Axon's cap when the homeserver's is unknown");

        // A provider can never raise the limit above Axon's own cap.
        *limit.0.lock().unwrap() = Some(axon_api::UploadLimit {
            max_bytes: 1024,
            homeserver_max_bytes: Some(1024),
        });
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"123456789"]).await,
            8,
        );

        assert_eq!(
            staged_files(dir.path(), account_id).await,
            3,
            "refused bodies leave no file"
        );
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 5: a body that declares a length over the limit is
    /// refused before it takes a writer, and the limit holds on the streamed
    /// count whether the declared length is low, absent or right.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_declared_length_is_only_a_hint() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let (service, limit) = limited_uploads(store.clone(), dir.path().into(), 1024);
        limit.set(1024, Some(4));

        // Every writer busy: a declared oversize is still refused at once.
        let held = service
            .concurrent_uploads
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let refused = tokio::time::timeout(
            Duration::from_secs(5),
            stage_body(&service, account_id, Some(5), vec![b"1"]),
        )
        .await
        .expect("refused without waiting for a writer");
        assert_too_large(refused, 4);
        drop(held);

        // A length that understates the body.
        assert_too_large(
            stage_body(&service, account_id, Some(2), vec![b"12", b"345"]).await,
            4,
        );
        // No length at all.
        assert_too_large(
            stage_body(&service, account_id, None, vec![b"12", b"345"]).await,
            4,
        );
        // A length that overstates a body that fits is not this check's
        // business: only an oversized one is refused early.
        stage_body(&service, account_id, Some(4), vec![b"12"])
            .await
            .expect("a body within the limit");

        assert_eq!(staged_files(dir.path(), account_id).await, 1);
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// Review of #1210: the early refusal of a declared oversize must not
    /// hide a missing (`404`) or inactive (`403`) account.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_declared_oversize_still_names_a_missing_or_inactive_account() {
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let (service, _limit) = limited_uploads(store.clone(), dir.path().into(), 4);

        let missing = stage_body(&service, Uuid::new_v4(), Some(5), vec![b"1"]).await;
        assert!(
            matches!(missing, Err(StageUploadError::NotFound(_))),
            "{missing:?}"
        );
        store
            .set_account_state(account_id, axon_store::AccountState::Deactivated)
            .await
            .expect("deactivate");
        let inactive = stage_body(&service, account_id, Some(5), vec![b"1"]).await;
        assert!(
            matches!(inactive, Err(StageUploadError::Forbidden(_))),
            "{inactive:?}"
        );
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 6: the limit can drop after staging, so a claim for
    /// a send rechecks it and releases a file that no longer fits.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_claim_rechecks_the_latest_limit() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let (service, limit) = limited_uploads(store.clone(), dir.path().into(), 1024);

        let staged = stage_body(&service, account_id, Some(8), vec![b"12345678"])
            .await
            .expect("staged before the homeserver answered");
        limit.set(1024, Some(4));
        assert_too_large(service.claim_upload(account_id, staged.upload_id).await, 4);
        let row = store
            .get_media_upload(account_id, staged.upload_id)
            .await
            .unwrap()
            .expect("the row is kept");
        assert_eq!(
            row.state,
            axon_store::MediaUploadState::Staged,
            "an over-limit claim is released"
        );

        limit.set(1024, Some(8));
        let claimed = service
            .claim_upload(account_id, staged.upload_id)
            .await
            .expect("fits again");
        assert_eq!(claimed.bytes, b"12345678");
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 4: a media send claims its original by reference,
    /// under the same limit recheck, and a file that is not the staged
    /// length, or is gone, releases the claim.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_send_claims_the_staged_file_without_reading_it() {
        use axon_api::{ClaimedBody, StagedUploadService};
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let (service, limit) = limited_uploads(store.clone(), dir.path().into(), 1024);
        let state = |upload_id| {
            let store = store.clone();
            async move {
                store
                    .get_media_upload(account_id, upload_id)
                    .await
                    .unwrap()
                    .expect("the row is kept")
                    .state
            }
        };

        let staged = stage_body(&service, account_id, Some(8), vec![b"12345678"])
            .await
            .expect("staged");
        let claimed = service
            .claim_upload_file(account_id, staged.upload_id)
            .await
            .expect("claimed");
        assert_eq!(claimed.size_bytes, 8);
        let ClaimedBody::File(path) = claimed.body else {
            panic!("claimed by reference");
        };
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"12345678");
        assert_eq!(
            state(staged.upload_id).await,
            axon_store::MediaUploadState::Sending
        );
        service
            .release_upload(account_id, staged.upload_id)
            .await
            .unwrap();

        // Over the latest limit.
        limit.set(1024, Some(4));
        assert!(matches!(
            service
                .claim_upload_file(account_id, staged.upload_id)
                .await,
            Err(StageUploadError::TooLarge { cap: 4 })
        ));
        assert_eq!(
            state(staged.upload_id).await,
            axon_store::MediaUploadState::Staged,
            "an over-limit claim is released"
        );
        limit.set(1024, Some(1024));

        // Not the staged length.
        tokio::fs::write(&path, b"1234").await.unwrap();
        assert!(matches!(
            service
                .claim_upload_file(account_id, staged.upload_id)
                .await,
            Err(StageUploadError::Invalid(_))
        ));
        assert_eq!(
            state(staged.upload_id).await,
            axon_store::MediaUploadState::Staged,
            "a mismatched claim is released"
        );

        // Gone.
        tokio::fs::remove_file(&path).await.unwrap();
        assert!(matches!(
            service
                .claim_upload_file(account_id, staged.upload_id)
                .await,
            Err(StageUploadError::NotFound(_))
        ));
        assert_eq!(
            state(staged.upload_id).await,
            axon_store::MediaUploadState::Staged,
            "a missing file's claim is released"
        );
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    use futures_util::StreamExt;
    use std::sync::Arc;
    use std::time::Instant;

    /// A service configured by `configure` over the defaults, staging under
    /// `root`.
    fn configured_uploads(
        store: axon_store::Store,
        root: PathBuf,
        configure: impl FnOnce(&mut axon_core::MediaConfig),
    ) -> super::FilesystemStagedUploads {
        let mut config = axon_core::MediaConfig {
            uploads_dir: root,
            ..axon_core::MediaConfig::default()
        };
        configure(&mut config);
        super::FilesystemStagedUploads::new(store, &config).expect("configure staged uploads")
    }

    fn file_request(account_id: Uuid, declared: Option<u64>) -> axon_api::StageUploadRequest {
        axon_api::StageUploadRequest {
            account_id,
            kind: axon_api::MediaUploadKindDto::File,
            filename: "file.bin".into(),
            content_type: None,
            declared_bytes: declared,
        }
    }

    /// A body that sends `first` and then nothing, without ending.
    fn stalling_body(first: &'static [u8]) -> axon_api::UploadStream {
        Box::pin(
            futures_util::stream::once(async move { Ok(bytes::Bytes::from_static(first)) })
                .chain(futures_util::stream::pending()),
        )
    }

    /// Poll `check` for up to two seconds: a failed upload's cleanup runs
    /// after its answer.
    async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        for _ in 0..200 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never true: {what}");
    }

    fn assert_timeout<T: std::fmt::Debug>(result: Result<T, StageUploadError>, says: &str) {
        match result {
            Err(StageUploadError::Timeout(message)) => {
                assert!(message.contains(says), "{message:?} lacks {says:?}")
            }
            other => panic!("expected a timeout saying {says:?}, got {other:?}"),
        }
    }

    /// ADR 0143 section 5: the body has no total deadline. One that keeps
    /// arriving for well past `upload_request_timeout_secs` is staged, since
    /// no gap in it reaches `upload_stall_timeout_secs`.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_progressing_upload_outlasts_the_request_timeout() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = configured_uploads(store.clone(), dir.path().into(), |config| {
            config.upload_request_timeout_secs = 1;
            config.upload_stall_timeout_secs = 1;
        });
        let body = futures_util::stream::iter(0..6).then(|_| async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(bytes::Bytes::from_static(b"slow"))
        });
        let started = Instant::now();
        let staged = service
            .stage_upload(file_request(account_id, None), Box::pin(body))
            .await
            .expect("a progressing upload is staged");
        assert!(started.elapsed() > Duration::from_secs(2));
        assert_eq!(staged.size_bytes, 24);
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 5: a body that stops arriving is cancelled after
    /// `upload_stall_timeout_secs`, its file is removed, and its writer and
    /// reserved bytes come back.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_stalled_upload_is_cancelled_and_gives_back_its_writer_and_bytes() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = configured_uploads(store.clone(), dir.path().into(), |config| {
            config.max_concurrent_uploads = 1;
            config.upload_request_timeout_secs = 1;
            config.upload_stall_timeout_secs = 1;
        });
        service.rebuild_budget().await.unwrap();
        let baseline = service.budget.used();

        let started = Instant::now();
        let stalled = service
            .stage_upload(file_request(account_id, Some(10)), stalling_body(b"1234"))
            .await;
        assert_timeout(stalled, "stalled");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(3),
            "{elapsed:?}"
        );
        eventually("the stalled upload's bytes are given back", || {
            service.budget.used() == baseline
        })
        .await;
        assert_eq!(staged_files(dir.path(), account_id).await, 0);

        // The only writer is free again.
        stage_body(&service, account_id, None, vec![b"after"])
            .await
            .expect("the writer came back");
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// A failed upload whose file cannot be removed keeps its bytes counted,
    /// as a file with no row, and the sweeper's reclaim removes it once it
    /// can. A read-only account directory makes the unlink fail.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_failed_upload_whose_file_stays_keeps_its_bytes_counted() {
        use axon_api::StagedUploadService;
        use std::os::unix::fs::PermissionsExt;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(configured_uploads(
            store.clone(),
            dir.path().into(),
            |config| {
                config.upload_stall_timeout_secs = 1;
            },
        ));
        service.rebuild_budget().await.unwrap();
        let baseline = service.budget.used();
        let account_dir = dir.path().join(account_id.to_string());
        let set_mode = |mode| {
            std::fs::set_permissions(&account_dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };

        let upload = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .stage_upload(file_request(account_id, Some(10)), stalling_body(b"1234"))
                    .await
            })
        };
        eventually("the upload's file exists", || {
            std::fs::read_dir(&account_dir).is_ok_and(|mut entries| entries.next().is_some())
        })
        .await;
        set_mode(0o555);
        if std::fs::File::create(account_dir.join("probe")).is_ok() {
            // Root ignores the mode, so the unlink cannot be made to fail.
            set_mode(0o755);
            let _ = upload.await;
            store.delete_account_row(account_id).await.expect("cleanup");
            return;
        }
        assert_timeout(upload.await.unwrap(), "stalled");
        eventually("the file stays counted as a tracked file", || {
            service.budget.tracked().len() == 1
        })
        .await;
        assert_eq!(service.budget.used(), baseline + 10);
        let files = || std::fs::read_dir(&account_dir).unwrap().count();
        assert_eq!(files(), 1);
        let writers = service.concurrent_uploads.clone();
        eventually("the writer is free", || {
            writers.available_permits() == service.concurrent_uploads_total
        })
        .await;

        set_mode(0o755);
        service.reclaim_rowless_files().await;
        assert_eq!(service.budget.used(), baseline);
        assert!(service.budget.tracked().is_empty());
        assert_eq!(files(), 0);
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 5: `upload_request_timeout_secs` still bounds the
    /// wait for a writer, now that the body has no total deadline to end a
    /// slow upload holding one.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn waiting_for_a_writer_is_bounded() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = Arc::new(configured_uploads(
            store.clone(),
            dir.path().into(),
            |config| {
                config.max_concurrent_uploads = 1;
                config.upload_request_timeout_secs = 1;
                config.upload_stall_timeout_secs = 5;
            },
        ));
        let holder = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .stage_upload(file_request(account_id, None), stalling_body(b"held"))
                    .await
            })
        };
        let writers = service.concurrent_uploads.clone();
        eventually("the first upload holds the only writer", || {
            writers.available_permits() == 0
        })
        .await;

        let started = Instant::now();
        let refused = stage_body(&service, account_id, None, vec![b"queued"]).await;
        assert_timeout(refused, "no upload slot came free within 1s");
        assert!(started.elapsed() < Duration::from_secs(3));

        assert_timeout(holder.await.unwrap(), "stalled");
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// A body of empty chunks is no progress. One that is always ready
    /// must still stall, though `timeout_at` polls it before its clock. The
    /// empty chunks end after three seconds, so a regression stages the
    /// upload and fails here rather than spinning forever.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_body_of_empty_chunks_stalls() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = configured_uploads(store.clone(), dir.path().into(), |config| {
            config.upload_stall_timeout_secs = 1;
        });
        let started = Instant::now();
        let empty = futures_util::stream::repeat_with(|| Ok(bytes::Bytes::new()))
            .take_while(move |_| std::future::ready(started.elapsed() < Duration::from_secs(3)));
        let body =
            futures_util::stream::once(async { Ok(bytes::Bytes::from_static(b"x")) }).chain(empty);
        let stalled = service
            .stage_upload(file_request(account_id, None), Box::pin(body))
            .await;
        assert_timeout(stalled, "stalled");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        eventually("the stalled upload's file is removed", || {
            std::fs::read_dir(dir.path().join(account_id.to_string()))
                .map(|entries| entries.count() == 0)
                .unwrap_or(true)
        })
        .await;
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 6: a full budget is refused before a writer is
    /// taken, so a refused upload neither waits for one nor holds one, and
    /// an upload of unknown length is refused when not one more byte fits.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_full_budget_refuses_without_waiting_for_a_writer() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        uploads(store.clone(), dir.path().into())
            .sweep_expired()
            .await;
        let others = rows_bytes(&store).await;
        let service = Arc::new(configured_uploads(
            store.clone(),
            dir.path().into(),
            |config| {
                config.max_concurrent_uploads = 1;
                config.max_upload_bytes = 4;
                config.max_staged_upload_bytes = Some(others + 4);
                config.upload_request_timeout_secs = 5;
                config.upload_stall_timeout_secs = 5;
            },
        ));
        // The only writer, and every byte of the budget, held by one upload.
        let holder = {
            let service = service.clone();
            tokio::spawn(async move {
                service
                    .stage_upload(file_request(account_id, Some(4)), stalling_body(b"held"))
                    .await
            })
        };
        let writers = service.concurrent_uploads.clone();
        eventually("the first upload holds the only writer", || {
            writers.available_permits() == 0
        })
        .await;
        assert_eq!(service.budget.used(), others + 4);

        let started = Instant::now();
        assert_budget_full(stage_body(&service, account_id, Some(1), vec![b"x"]).await);
        assert_budget_full(
            service
                .stage_upload(file_request(account_id, None), stalling_body(b"x"))
                .await,
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        holder.abort();
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// The bytes every row in the database stands for: what a rebuilt
    /// budget starts from.
    async fn rows_bytes(store: &axon_store::Store) -> u64 {
        store
            .list_media_upload_footprints()
            .await
            .unwrap()
            .iter()
            .map(|row| row.size_bytes as u64)
            .sum()
    }

    fn assert_budget_full<T: std::fmt::Debug>(result: Result<T, StageUploadError>) {
        assert!(
            matches!(result, Err(StageUploadError::BudgetFull)),
            "expected BudgetFull, got {result:?}"
        );
    }

    /// ADR 0143 section 6: the budget counts staged and claimed files across
    /// a restart, refuses a declared or streamed body that would pass it
    /// without leaving a file behind, and gets its bytes back from explicit
    /// deletion, a completed send, an account's deletion and the expiry
    /// sweep.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn the_staging_budget_is_enforced_rebuilt_and_released() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        // Rows other tests left count too, so the budget is set above them.
        // Expired ones would go in the first reconcile, so sweep them now.
        uploads(store.clone(), dir.path().into())
            .sweep_expired()
            .await;
        let others = rows_bytes(&store).await;
        let configure = |config: &mut axon_core::MediaConfig| {
            config.max_upload_bytes = 8;
            config.max_staged_upload_bytes = Some(others + 10);
        };
        let service = configured_uploads(store.clone(), dir.path().into(), configure);

        let first = stage_body(&service, account_id, Some(6), vec![b"123456"])
            .await
            .expect("fits");
        assert_eq!(service.budget.used(), others + 6);
        // A declared length that cannot fit is refused before it is written.
        assert_budget_full(stage_body(&service, account_id, Some(6), vec![b"abcdef"]).await);
        // So is a streamed body, once it passes the budget.
        assert_budget_full(stage_body(&service, account_id, None, vec![b"abc", b"def"]).await);
        eventually("refused bodies give their bytes back", || {
            service.budget.used() == others + 6
        })
        .await;
        assert_eq!(staged_files(dir.path(), account_id).await, 1);

        // Explicit deletion gives the bytes back.
        service
            .delete_upload(account_id, first.upload_id)
            .await
            .unwrap();
        let second = stage_body(&service, account_id, None, vec![b"123", b"456"])
            .await
            .expect("fits after the deletion");
        // A claimed file still counts, and so does a released one.
        service
            .claim_upload_file(account_id, second.upload_id)
            .await
            .unwrap();
        assert_budget_full(stage_body(&service, account_id, Some(6), vec![b"abcdef"]).await);
        service
            .release_upload(account_id, second.upload_id)
            .await
            .unwrap();
        assert_budget_full(stage_body(&service, account_id, Some(6), vec![b"abcdef"]).await);
        drop(service);

        // A restart counts the staged file from its row.
        let service = configured_uploads(store.clone(), dir.path().into(), configure);
        service.reconcile_boot().await;
        assert_eq!(service.budget.used(), others + 6);
        assert_budget_full(stage_body(&service, account_id, Some(6), vec![b"abcdef"]).await);

        // A completed send gives the bytes back.
        service
            .claim_upload_file(account_id, second.upload_id)
            .await
            .unwrap();
        service
            .complete_upload(account_id, second.upload_id)
            .await
            .unwrap();
        let third = stage_body(&service, account_id, Some(6), vec![b"abcdef"])
            .await
            .expect("fits after the send");

        // Deleting the account leaves its file until the sweeper's reclaim.
        let third_path = dir
            .path()
            .join(account_id.to_string())
            .join(third.upload_id.to_string());
        assert!(third_path.exists());
        store.delete_account_row(account_id).await.expect("delete");
        assert_eq!(service.budget.used(), others + 6);
        service.reclaim_rowless_files().await;
        assert_eq!(service.budget.used(), others);
        assert!(!third_path.exists());
        drop(service);

        // The expiry sweep gives an unsent upload's bytes back.
        let account_id = test_account(&store).await;
        let service = configured_uploads(store.clone(), dir.path().into(), |config| {
            configure(config);
            config.staged_upload_ttl_secs = 1;
        });
        service.reconcile_boot().await;
        stage_body(&service, account_id, Some(6), vec![b"123456"])
            .await
            .expect("fits");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_budget_full(stage_body(&service, account_id, Some(6), vec![b"abcdef"]).await);
        service.sweep_expired().await;
        stage_body(&service, account_id, Some(6), vec![b"abcdef"])
            .await
            .expect("fits after the sweep");
        store.delete_account_row(account_id).await.expect("cleanup");
    }

    /// ADR 0143 section 6: reconcile removes a temporary file a crash left
    /// and rebuilds the budget from the rows alone, before any reservation.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn boot_rebuilds_the_budget_after_removing_temporaries() {
        use axon_api::StagedUploadService;
        let store = connect_store().await;
        let account_id = test_account(&store).await;
        let dir = tempfile::tempdir().unwrap();
        let service = uploads(store.clone(), dir.path().into());
        assert!(!service.budget.is_ready(), "nothing is counted before boot");
        service.sweep_expired().await;
        let others = rows_bytes(&store).await;
        let staged = stage_body(&service, account_id, None, vec![b"kept"])
            .await
            .unwrap();
        let account_dir = dir.path().join(account_id.to_string());
        let leftover = account_dir.join(format!(".{}.tmp", Uuid::new_v4()));
        std::fs::write(&leftover, vec![0; 4096]).unwrap();
        drop(service);

        let service = uploads(store.clone(), dir.path().into());
        service.reconcile_boot().await;
        assert!(service.budget.is_ready());
        assert!(!leftover.exists(), "a crash's temporary file is removed");
        assert_eq!(service.budget.used(), others + 4);
        service
            .delete_upload(account_id, staged.upload_id)
            .await
            .unwrap();
        assert_eq!(service.budget.used(), others);
        store.delete_account_row(account_id).await.expect("cleanup");
    }
}
