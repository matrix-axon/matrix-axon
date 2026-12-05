//! `/send <path> [caption]`: stage a local file and send it into the selected
//! room (ADR 0059/0062), with the upload kinds and per-send `txn_id` of
//! ADR 0142 and the advertised upload limit of ADR 0143 section 6 (#1212).

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use reqwest::StatusCode;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::api::{ApiError, CapabilitiesDto, MediaUploadLimit, SendRelation};

use super::completion::quote_path_for_send;
use super::lifecycle::LifecycleOutcome;
use super::{expand_send_path, App, Mode, RoomKey, Status};

/// Largest local file `/send` will read into memory to stage for upload.
/// Mirrors `api::MAX_MEDIA_BYTES`'s reasoning for downloads (root AGENTS.md's
/// "never size a buffer or allocation directly from a number the peer
/// controls" applies equally to a user-supplied local path): without this,
/// `/send`-ing a huge or pathological file (an accidentally-dropped video, a
/// device path) would buffer the whole thing into a `Vec<u8>` unconditionally.
///
/// It is also the limit assumed for a server that advertises none. It stays
/// beside the advertised limit until the TUI streams uploads (#1291).
pub(super) const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024;

/// How long a failed send's `txn_id` is offered to a repeat of the same
/// `/send`: as long as the server remembers a successful send's id (ADR 0142
/// section 4).
const RETRY_TXN_REMEMBERED_FOR: Duration = Duration::from_secs(10 * 60);
/// The most failed sends whose `txn_id`s are kept at once.
const RETRIES_KEPT: usize = 16;

/// What a `/send` may use beyond ADR 0059's `image` and `file` kinds, from
/// `GET /v1/capabilities`. The default is what a server that predates the
/// fields (or the route) supports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MediaSendSupport {
    /// Staging accepts `kind=video`.
    video: bool,
    /// Staging accepts `kind=audio`.
    audio: bool,
    /// `send-media` applies `txn_id` (`send_media_thumbnails`).
    txn_ids: bool,
}

impl MediaSendSupport {
    /// Read the capabilities answer. A server without the route answers its
    /// `/v1` catch-all `404` (a `405` or `501` from a proxy means the same),
    /// and gets only `image` and `file`, as the TUI always sent, which every
    /// server accepts.
    ///
    /// Any other failure is returned, so the send stops: a new server that
    /// could not answer (a `5xx`, a `429`, a timeout) would otherwise get a
    /// video as `m.file`, which can't be turned into `m.video` afterwards,
    /// and a `send-media` with no `txn_id` that a retry could post twice.
    pub(crate) fn from_capabilities(
        result: Result<CapabilitiesDto, ApiError>,
    ) -> Result<Self, ApiError> {
        let capabilities = match result {
            Ok(capabilities) => capabilities,
            Err(ApiError::Status {
                status:
                    StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED,
                ..
            }) => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let kinds = capabilities.media_upload_kinds.unwrap_or_default();
        let lists = |kind: &str| kinds.iter().any(|listed| listed == kind);
        Ok(Self {
            video: lists("video"),
            audio: lists("audio"),
            txn_ids: capabilities.send_media_thumbnails,
        })
    }
}

/// Why a `/send` stopped when the server's capabilities could not be read.
/// Nothing was uploaded, and the line comes back for Enter to try again.
fn capabilities_failure(filename: &str, err: &ApiError) -> String {
    format!("{filename} was not sent: the server's media features could not be read ({err})")
}

/// The MIME type `/send` declares for a filename, from its extension: good
/// enough for the server's kind checks, not an attempt to be exhaustive.
pub(crate) fn media_content_type(filename: &str) -> &'static str {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

/// The upload kind for `content_type` (ADR 0142 section 1): `video/*` and
/// `audio/*` go as `video` and `audio`, so the event is `m.video` or
/// `m.audio`, only when the server lists that kind. Otherwise they go as
/// `file`, which the server sends as `m.file`, as it always has.
pub(crate) fn upload_kind(content_type: &str, support: MediaSendSupport) -> &'static str {
    match content_type.split('/').next() {
        Some("image") => "image",
        Some("video") if support.video => "video",
        Some("audio") if support.audio => "audio",
        _ => "file",
    }
}

/// The most `/send` stages for an account, and why that much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadCap {
    /// The account's limit, as the server advertises it.
    Advertised(u64),
    /// The server advertises no limit, so the TUI assumes 100 MiB.
    Assumed,
    /// The advertised limit is above what the TUI reads into memory.
    ReadBound,
}

impl UploadCap {
    /// `min(advertised, MAX_UPLOAD_BYTES)`, keeping which one it was.
    pub(crate) fn for_limit(advertised: Option<MediaUploadLimit>) -> Self {
        match advertised {
            None => Self::Assumed,
            Some(limit) if limit.max_bytes > MAX_UPLOAD_BYTES => Self::ReadBound,
            Some(limit) => Self::Advertised(limit.max_bytes),
        }
    }

    pub(crate) fn bytes(self) -> u64 {
        match self {
            Self::Advertised(bytes) => bytes,
            Self::Assumed | Self::ReadBound => MAX_UPLOAD_BYTES,
        }
    }

    /// Refuse a file of `size` bytes that is over the cap, saying which
    /// limit refused it.
    pub(crate) fn check(self, filename: &str, size: u64) -> Result<(), String> {
        let cap = self.bytes();
        if size <= cap {
            return Ok(());
        }
        // The size rounds up and the limit down, so a file just over the
        // limit never reads as the same number.
        let size = mib(size, f64::ceil);
        let limit = mib(cap, f64::floor);
        Err(match self {
            Self::Advertised(_) => {
                format!("{filename} is {size} MiB, over this account's {limit} MiB upload limit")
            }
            Self::Assumed => format!("{filename} is {size} MiB, over the {limit} MiB /send limit"),
            Self::ReadBound => format!(
                "{filename} is {size} MiB, over the {limit} MiB /send reads into memory \
                 (the account's limit is higher)"
            ),
        })
    }
}

/// `bytes` in MiB to one decimal place, rounded by `round`, without a
/// trailing `.0`.
fn mib(bytes: u64, round: fn(f64) -> f64) -> String {
    let tenths = round(bytes as f64 * 10.0 / (1024.0 * 1024.0)) as u64;
    if tenths.is_multiple_of(10) {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// Everything that makes two `/send`s the same send, so that a repeat of
/// one that failed can reuse its `txn_id` (ADR 0142 section 4). The server
/// cannot tell files apart, so the file's size and modification time stand
/// in for its contents: an edited file is a new send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MediaSendIdentity {
    pub(crate) room: RoomKey,
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) modified: Option<SystemTime>,
    pub(crate) caption: Option<String>,
    pub(crate) reply_to: Option<String>,
    pub(crate) thread_root: Option<String>,
}

/// A `send-media` that failed with a `txn_id`, kept so that the same `/send`
/// again joins it, or gets its event, rather than posting the file twice.
#[derive(Debug, Clone)]
pub(crate) struct MediaSendRetry {
    pub(crate) identity: MediaSendIdentity,
    pub(crate) txn_id: String,
    pub(crate) failed_at: Instant,
}

/// The `txn_id`s of recent failed sends, one per send. Each is kept until
/// its own send succeeds or [`RETRY_TXN_REMEMBERED_FOR`] passes, so another
/// send in between, failed or not, does not cost it its id.
#[derive(Debug, Clone, Default)]
pub(crate) struct MediaSendRetries(Vec<MediaSendRetry>);

impl MediaSendRetries {
    /// The `txn_id` for a send of `identity`: a remembered failed send's,
    /// when it is the same send and still remembered, or a fresh one.
    pub(crate) fn txn_id_for(&self, identity: &MediaSendIdentity, now: Instant) -> String {
        self.0
            .iter()
            .find(|retry| retry.identity == *identity && !retry.expired(now))
            .map(|retry| retry.txn_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string())
    }

    /// A send failed: keep its id, in place of any older entry for the same
    /// send, dropping expired entries and, past [`RETRIES_KEPT`], the oldest.
    pub(crate) fn remember(&mut self, retry: MediaSendRetry, now: Instant) {
        self.0
            .retain(|kept| !kept.expired(now) && kept.identity != retry.identity);
        self.0.push(retry);
        if self.0.len() > RETRIES_KEPT {
            self.0.remove(0);
        }
    }

    /// A send succeeded under `txn_id`: forget that id, and only that one.
    pub(crate) fn forget(&mut self, txn_id: &str) {
        self.0.retain(|kept| kept.txn_id != txn_id);
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl MediaSendRetry {
    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.failed_at) >= RETRY_TXN_REMEMBERED_FOR
    }
}

/// A `/send` as the user typed it, with the reply or thread target it
/// consumed, so that a failed one can be put back for Enter to retry.
#[derive(Debug, Clone, Default)]
pub(crate) struct MediaSendRequest {
    /// The path as typed, before `~` expansion.
    pub(crate) path: String,
    pub(crate) caption: Option<String>,
    /// The `/reply` target the send took.
    pub(crate) reply_to: Option<String>,
    /// The `/thread` target the send took. An open thread panel's root is
    /// not one: the panel supplies it again.
    pub(crate) pending_thread: Option<String>,
}

/// The status text for a `send-media` that failed. A send with no answer,
/// or a `5xx`, may still have been posted, so it says so: with a `txn_id`
/// the same `/send` again is safe, and without one it would post twice. A
/// `4xx`, a `429` included, refused the send, and shows the server's message.
pub(crate) fn send_media_failure(err: &ApiError, has_txn_id: bool) -> String {
    let unanswered = match err {
        ApiError::Request(_) => true,
        ApiError::Status { status, .. } => status.is_server_error(),
        _ => false,
    };
    if !unanswered {
        return err.to_string();
    }
    if has_txn_id {
        format!("{err}; it may still arrive, and the same /send again will not post it twice")
    } else {
        format!("{err}; it may still arrive, so check the room before sending it again")
    }
}

impl App {
    /// `/send <path> [caption]` (ADR 0059/0062): stage `path`'s bytes then
    /// send them into the current room. Runs entirely off the event loop
    /// (root AGENTS.md "never `await` an API call from key handling") and
    /// reports back through the same `lifecycle_tx`/`LifecycleOutcome`
    /// channel `send_message_to_room` uses, so the busy status line survives
    /// until the result lands. No optimistic local echo — the sent event
    /// arrives over `/v1/ws` like any other mutation.
    ///
    /// Each send first asks the server what it supports and the account's
    /// upload limit, so an upgrade on either side takes effect at the next
    /// `/send` (#1212).
    pub(super) fn send_media_to_room(&mut self, path: String, caption: Option<String>) {
        let Some(room) = self.selected_room().cloned() else {
            self.status = Status::from("select a room before sending".to_owned());
            return;
        };
        let Some(tx) = self.lifecycle_tx.clone() else {
            return;
        };
        if self.media_send_busy {
            self.status = Status::Info("a /send upload is already in progress".to_owned());
            return;
        }
        // Consume any pending reply/thread target the same way a plain send
        // does (ADR 0032 M4), so /reply and /thread compose identically for
        // media.
        let request = MediaSendRequest {
            path: path.clone(),
            caption: caption.clone(),
            reply_to: self.pending_reply.take(),
            pending_thread: self.pending_thread.take(),
        };
        let reply_to = request.reply_to.clone();
        let thread_root = request
            .pending_thread
            .clone()
            .or_else(|| self.thread_panel.clone());
        let key = RoomKey {
            account_id: room.account_id,
            room_id: room.room_id.clone(),
        };
        let fs_path = expand_send_path(&path);
        let filename = fs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        // The last account read's limit, for when this send's own read fails.
        let known_limit = self
            .accounts
            .client_visible
            .iter()
            .chain(self.accounts.accounts.iter())
            .find(|account| account.account_id == room.account_id)
            .and_then(|account| account.media_upload_limit);
        let remembered = self.media_send_retries.clone();
        self.media_send_busy = true;
        self.status = Status::Info(format!("uploading {filename}…"));

        let client = self.client.clone();
        tokio::spawn(async move {
            let mut attempt = None;
            let result = async {
                let metadata = tokio::fs::metadata(&fs_path)
                    .await
                    .map_err(|err| format!("read failed: {err}"))?;
                let (capabilities, account) = tokio::join!(
                    client.get_capabilities(),
                    client.get_account(room.account_id)
                );
                let support = MediaSendSupport::from_capabilities(capabilities)
                    .map_err(|err| capabilities_failure(&filename, &err))?;
                let advertised = match account {
                    Ok(account) => account.media_upload_limit,
                    Err(_) => known_limit,
                };
                let cap = UploadCap::for_limit(advertised);
                cap.check(&filename, metadata.len())?;
                // The size checked above is from before the network round
                // trip. What is sent, and remembered for a retry, is what
                // this read returns, and a file that changes while it is
                // read is not sent at all.
                let before = tokio::fs::metadata(&fs_path)
                    .await
                    .map_err(|err| format!("read failed: {err}"))?;
                let bytes = read_bounded(&fs_path, cap.bytes())
                    .await
                    .map_err(|err| format!("read failed: {err}"))?
                    .ok_or_else(|| {
                        // The file grew past the cap after the size check.
                        cap.check(&filename, cap.bytes() + 1).unwrap_err()
                    })?;
                let after = tokio::fs::metadata(&fs_path)
                    .await
                    .map_err(|err| format!("read failed: {err}"))?;
                let size = bytes.len() as u64;
                if before.len() != size
                    || after.len() != size
                    || before.modified().ok() != after.modified().ok()
                {
                    return Err(format!(
                        "{filename} changed while it was read; send it again once it is complete"
                    ));
                }
                let content_type = media_content_type(&filename);
                let kind = upload_kind(content_type, support);
                let staged = client
                    .stage_upload(room.account_id, kind, &filename, Some(content_type), bytes)
                    .await
                    .map_err(|err| err.to_string())?;
                let txn_id = support.txn_ids.then(|| {
                    let identity = MediaSendIdentity {
                        room: key.clone(),
                        path: fs_path.clone(),
                        size,
                        modified: after.modified().ok(),
                        caption: caption.clone(),
                        reply_to: reply_to.clone(),
                        thread_root: thread_root.clone(),
                    };
                    let txn_id = remembered.txn_id_for(&identity, Instant::now());
                    attempt = Some((identity, txn_id.clone()));
                    txn_id
                });
                let relation = SendRelation {
                    reply_to: reply_to.as_deref(),
                    thread_root: thread_root.as_deref(),
                };
                client
                    .send_media(
                        room.account_id,
                        &room.room_id,
                        staged.upload_id,
                        caption.as_deref(),
                        relation,
                        txn_id.as_deref(),
                    )
                    .await
                    .map(|r| r.event_id)
                    .map_err(|err| send_media_failure(&err, txn_id.is_some()))
            }
            .await;
            let retry = attempt.map(|(identity, txn_id)| MediaSendRetry {
                identity,
                txn_id,
                failed_at: Instant::now(),
            });
            let _ = tx.send(LifecycleOutcome::MediaSent {
                key,
                result,
                retry,
                request,
            });
        });
    }

    /// Settle a `/send`'s outcome. A success forgets its own `txn_id` and
    /// no other. A failed `send-media` that carried one keeps it, and any
    /// failure puts the `/send` line back, with the reply or thread target
    /// it took, so Enter retries the same send under the same id.
    pub(super) fn settle_media_send(
        &mut self,
        key: &RoomKey,
        succeeded: bool,
        retry: Option<MediaSendRetry>,
        request: MediaSendRequest,
    ) {
        match (succeeded, retry) {
            (true, Some(retry)) => self.media_send_retries.forget(&retry.txn_id),
            (true, None) => {}
            (false, retry) => {
                if let Some(retry) = retry {
                    self.media_send_retries.remember(retry, Instant::now());
                }
                self.restore_send_line_if_composer_is_empty(key, request);
            }
        }
    }

    /// Put `/send <path> [caption]` back, and the target it took, as a failed
    /// `/join` is put back. Only into the room it was sent from, only when
    /// the composer is empty, and only when no new reply or thread target
    /// has been set since: anything the user did in the meantime stays.
    fn restore_send_line_if_composer_is_empty(&mut self, key: &RoomKey, request: MediaSendRequest) {
        let same_room = self
            .selected_room()
            .is_some_and(|room| RoomKey::from(room) == *key);
        if !same_room
            || self.mode != Mode::Compose
            || !self.input.buffer.is_empty()
            || self.pending_reply.is_some()
            || self.pending_thread.is_some()
        {
            return;
        }
        let mut line = format!("/send {}", quote_path_for_send(&request.path));
        if let Some(caption) = &request.caption {
            line.push(' ');
            line.push_str(caption);
        }
        self.input.buffer = line;
        self.move_cursor_to_end();
        self.pending_reply = request.reply_to;
        self.pending_thread = request.pending_thread;
    }
}

/// Read `path` whole, or `None` when it holds more than `limit` bytes, so a
/// file that grows after its size was checked cannot exceed the bound.
async fn read_bounded(path: &std::path::Path, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn capabilities(kinds: Option<&[&str]>, thumbnails: bool) -> CapabilitiesDto {
        CapabilitiesDto {
            media_upload_kinds: kinds.map(|kinds| kinds.iter().map(|k| (*k).to_owned()).collect()),
            send_media_thumbnails: thumbnails,
        }
    }

    fn status(status: StatusCode) -> ApiError {
        ApiError::Status {
            status,
            message: "error".to_owned(),
        }
    }

    fn limit(max_bytes: u64) -> Option<MediaUploadLimit> {
        Some(MediaUploadLimit {
            max_bytes,
            homeserver_max_bytes: Some(max_bytes),
        })
    }

    #[test]
    fn video_and_audio_go_as_their_kinds_when_the_server_lists_them() {
        let support = MediaSendSupport::from_capabilities(Ok(capabilities(
            Some(&["image", "file", "video", "audio"]),
            true,
        )))
        .unwrap();
        for (filename, kind, content_type) in [
            ("clip.mp4", "video", "video/mp4"),
            ("clip.MOV", "video", "video/quicktime"),
            ("clip.webm", "video", "video/webm"),
            ("song.mp3", "audio", "audio/mpeg"),
            ("memo.m4a", "audio", "audio/mp4"),
            ("voice.ogg", "audio", "audio/ogg"),
            ("photo.jpg", "image", "image/jpeg"),
            ("notes.pdf", "file", "application/pdf"),
            ("blob", "file", "application/octet-stream"),
        ] {
            let declared = media_content_type(filename);
            assert_eq!(declared, content_type, "{filename}");
            assert_eq!(upload_kind(declared, support), kind, "{filename}");
        }
    }

    #[test]
    fn a_server_without_the_kinds_gets_file_as_before() {
        // The TUI upgraded first: an older server has no `video` or `audio`
        // kind (or no capabilities route at all), and would refuse them.
        let older = [
            Ok(capabilities(None, false)),
            Ok(capabilities(Some(&["image", "file"]), false)),
            Err(status(StatusCode::NOT_FOUND)),
            Err(status(StatusCode::METHOD_NOT_ALLOWED)),
            Err(status(StatusCode::NOT_IMPLEMENTED)),
        ];
        for answer in older {
            let support = MediaSendSupport::from_capabilities(answer).unwrap();
            assert_eq!(support, MediaSendSupport::default());
            assert_eq!(upload_kind("video/mp4", support), "file");
            assert_eq!(upload_kind("audio/mpeg", support), "file");
            assert_eq!(upload_kind("image/png", support), "image");
        }
        // Only the kinds listed are used.
        let video_only =
            MediaSendSupport::from_capabilities(Ok(capabilities(Some(&["video"]), false))).unwrap();
        assert_eq!(upload_kind("video/mp4", video_only), "video");
        assert_eq!(upload_kind("audio/mpeg", video_only), "file");
        assert!(!video_only.txn_ids);
    }

    #[test]
    fn a_server_that_cannot_answer_is_not_taken_for_an_older_one() {
        // A new server that fails to answer would send a video as `m.file`,
        // for good, and drop the `txn_id`; the send stops instead.
        let failures = [
            status(StatusCode::INTERNAL_SERVER_ERROR),
            status(StatusCode::SERVICE_UNAVAILABLE),
            status(StatusCode::GATEWAY_TIMEOUT),
            status(StatusCode::TOO_MANY_REQUESTS),
            status(StatusCode::UNAUTHORIZED),
            ApiError::Request("request timed out".to_owned()),
            ApiError::Json(serde_json::from_str::<CapabilitiesDto>("<html>").unwrap_err()),
        ];
        for failure in failures {
            let shown = failure.to_string();
            let err = MediaSendSupport::from_capabilities(Err(failure)).unwrap_err();
            assert_eq!(err.to_string(), shown);
        }
        assert_eq!(
            capabilities_failure(
                "clip.mp4",
                &ApiError::Request("request timed out".to_owned())
            ),
            "clip.mp4 was not sent: the server's media features could not be read \
             (request timed out)"
        );
    }

    #[test]
    fn the_advertised_limit_is_used_when_present_and_100_mib_when_absent() {
        assert_eq!(UploadCap::for_limit(None).bytes(), 100 * MIB);
        assert_eq!(UploadCap::for_limit(limit(10 * MIB)).bytes(), 10 * MIB);
        // Above the read bound, the read bound holds until uploads stream.
        assert_eq!(
            UploadCap::for_limit(limit(1024 * MIB)),
            UploadCap::ReadBound
        );
        assert_eq!(UploadCap::for_limit(limit(1024 * MIB)).bytes(), 100 * MIB);
        assert_eq!(
            UploadCap::for_limit(limit(100 * MIB)),
            UploadCap::Advertised(100 * MIB)
        );
    }

    #[test]
    fn a_refusal_names_the_limit_that_refused() {
        let eleven_mb = 11_000_000;
        assert_eq!(
            UploadCap::for_limit(limit(10 * MIB)).check("clip.mp4", eleven_mb),
            Err("clip.mp4 is 10.5 MiB, over this account's 10 MiB upload limit".to_owned())
        );
        assert_eq!(
            UploadCap::for_limit(None).check("clip.mp4", 150 * MIB),
            Err("clip.mp4 is 150 MiB, over the 100 MiB /send limit".to_owned())
        );
        assert!(UploadCap::for_limit(limit(1024 * MIB))
            .check("clip.mp4", 150 * MIB)
            .unwrap_err()
            .contains("over the 100 MiB /send reads into memory"));
        assert_eq!(
            UploadCap::for_limit(limit(10 * MIB)).check("clip.mp4", 10 * MIB),
            Ok(())
        );
        // One byte over never reads as equal to the limit.
        assert_eq!(
            UploadCap::for_limit(limit(10 * MIB)).check("a", 10 * MIB + 1),
            Err("a is 10.1 MiB, over this account's 10 MiB upload limit".to_owned())
        );
        assert_eq!(
            UploadCap::for_limit(limit(50_000_000)).check("a", 50_000_001),
            Err("a is 47.7 MiB, over this account's 47.6 MiB upload limit".to_owned())
        );
    }

    #[tokio::test]
    async fn read_bounded_refuses_a_file_past_the_limit() {
        let dir = std::env::temp_dir().join(format!("axon-tui-read-bounded-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        std::fs::write(&path, [7u8; 10]).unwrap();
        assert_eq!(read_bounded(&path, 10).await.unwrap(), Some(vec![7u8; 10]));
        assert_eq!(read_bounded(&path, 9).await.unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn identity() -> MediaSendIdentity {
        MediaSendIdentity {
            room: RoomKey {
                account_id: Uuid::nil(),
                room_id: "!room:example.com".to_owned(),
            },
            path: PathBuf::from("/home/user/clip.mp4"),
            size: 42,
            modified: Some(SystemTime::UNIX_EPOCH),
            caption: Some("look".to_owned()),
            reply_to: None,
            thread_root: None,
        }
    }

    #[test]
    fn the_same_send_again_reuses_its_txn_id() {
        let now = Instant::now();
        let mut retries = MediaSendRetries::default();
        retries.remember(retry(identity(), "first", now), now);
        assert_eq!(retries.txn_id_for(&identity(), now), "first");

        // Anything that makes it another send gets a new id.
        let changes: [fn(&mut MediaSendIdentity); 5] = [
            |i| i.caption = Some("other".to_owned()),
            |i| i.size += 1,
            |i| i.modified = None,
            |i| i.room.room_id = "!other:example.com".to_owned(),
            |i| i.reply_to = Some("$event".to_owned()),
        ];
        for change in changes {
            assert_ne!(retries.txn_id_for(&changed(change), now), "first");
        }
        // And so does the same send once the server has forgotten the first.
        assert_ne!(
            retries.txn_id_for(&identity(), now + RETRY_TXN_REMEMBERED_FOR),
            "first"
        );
        let fresh = MediaSendRetries::default().txn_id_for(&identity(), now);
        assert_eq!(fresh.len(), 32);
        assert!(fresh.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    fn retry(identity: MediaSendIdentity, txn_id: &str, failed_at: Instant) -> MediaSendRetry {
        MediaSendRetry {
            identity,
            txn_id: txn_id.to_owned(),
            failed_at,
        }
    }

    fn changed(change: fn(&mut MediaSendIdentity)) -> MediaSendIdentity {
        let mut other = identity();
        change(&mut other);
        other
    }

    #[test]
    fn another_send_does_not_cost_a_failed_send_its_txn_id() {
        let now = Instant::now();
        let other = changed(|i| i.caption = Some("other".to_owned()));
        let mut retries = MediaSendRetries::default();
        retries.remember(retry(identity(), "first", now), now);

        // Another send fails, and another succeeds, under ids of their own.
        retries.remember(retry(other.clone(), "second", now), now);
        retries.forget("unrelated");
        assert_eq!(retries.txn_id_for(&identity(), now), "first");
        assert_eq!(retries.txn_id_for(&other, now), "second");

        // A send that fails again keeps one entry, and its success forgets
        // only that one.
        retries.remember(retry(identity(), "first", now), now);
        assert_eq!(retries.0.len(), 2);
        retries.forget("first");
        assert_ne!(retries.txn_id_for(&identity(), now), "first");
        assert_eq!(retries.txn_id_for(&other, now), "second");

        // The oldest goes past the cap, and expired ones on the next failure.
        let mut retries = MediaSendRetries::default();
        for n in 0..=RETRIES_KEPT {
            let mut identity = identity();
            identity.size = n as u64;
            retries.remember(retry(identity, &n.to_string(), now), now);
        }
        assert_eq!(retries.0.len(), RETRIES_KEPT);
        assert_eq!(retries.0[0].txn_id, "1");
        let later = now + RETRY_TXN_REMEMBERED_FOR;
        retries.remember(retry(identity(), "late", later), later);
        assert_eq!(retries.0.len(), 1);
    }

    #[test]
    fn a_send_without_an_answer_may_still_arrive() {
        let timeout = ApiError::Request("request timed out".to_owned());
        assert_eq!(
            send_media_failure(&timeout, true),
            "request timed out; it may still arrive, and the same /send again will not post it twice"
        );
        assert_eq!(
            send_media_failure(&timeout, false),
            "request timed out; it may still arrive, so check the room before sending it again"
        );
        let gateway = ApiError::Status {
            status: reqwest::StatusCode::GATEWAY_TIMEOUT,
            message: "timeout: homeserver".to_owned(),
        };
        assert!(send_media_failure(&gateway, true).contains("may still arrive"));
        // A refusal sent nothing, and shows the server's message as it is.
        let too_large = ApiError::Status {
            status: reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            message: "payload_too_large: upload exceeds 10485760 bytes".to_owned(),
        };
        assert_eq!(
            send_media_failure(&too_large, true),
            "HTTP 413 Payload Too Large: payload_too_large: upload exceeds 10485760 bytes"
        );
        let throttled = ApiError::Status {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            message: "rate_limited: slow down".to_owned(),
        };
        assert!(!send_media_failure(&throttled, true).contains("may still arrive"));
    }
}
