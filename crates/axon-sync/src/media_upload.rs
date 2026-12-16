//! Streamed upload of a media send's original to the homeserver (ADR 0143
//! sections 4 and 5).
//!
//! matrix-sdk's `Media::upload` takes the whole file as a `Vec<u8>`, and its
//! encrypted upload reads the file into one buffer and encrypts it into
//! another, so a send cost two to three times the file's size in memory. This
//! module sends the same `POST /_matrix/media/v3/upload` with a streamed body
//! instead. A blocking producer reads the staged file 64 KiB at a time and, in
//! an encrypted room, passes it through matrix-sdk-crypto's
//! [`AttachmentEncryptor`] (AES-256-CTR, with SHA-256 over the ciphertext).
//! Its chunks go to the request body through a channel two chunks deep, so
//! the original costs a few chunks of memory whatever its size.
//!
//! The request has no whole-request deadline. A stall watchdog fails the
//! upload when the transport takes no bytes of the body for
//! `media.upstream_upload_stall_timeout_secs`, and the homeserver then has
//! `media.upstream_upload_response_timeout_secs` from the last byte to answer.
//! A synchronous send still runs inside its own wall-clock bound.

use std::io::{self, Read};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;

use axon_core::{AttachmentBody, StagedFile};
use bytes::Bytes;
use http_body::{Frame, SizeHint};
use matrix_sdk::ruma::events::room::{EncryptedFile, MediaSource};
use matrix_sdk::ruma::OwnedMxcUri;
use matrix_sdk::{Client, RefreshTokenError};
use matrix_sdk_base::crypto::{AttachmentEncryptor, MediaEncryptionInfo};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::Value;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::bounded_body::{read_bounded_body, BoundedBodyError};
use crate::error::GatewayError;
use crate::upload_limits::UploadRefusals;

/// The most the producer reads into one chunk.
pub(crate) const CHUNK_BYTES: usize = 64 * 1024;
/// Chunks queued between the producer and the request body. With the one
/// the producer is filling, at most three chunks of the original are in
/// application memory at once.
const QUEUED_CHUNKS: usize = 2;
/// The most of the homeserver's answer read before parsing it.
const MAX_RESPONSE_BYTES: usize = 16 * 1024;
/// Connecting, including DNS and TLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How originals are uploaded: one pooled HTTP client and one concurrency
/// limit for the whole process, cheap to clone.
#[derive(Clone)]
pub struct OriginalUploads {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    permits: Arc<Semaphore>,
    stall: Duration,
    response: Duration,
}

impl std::fmt::Debug for OriginalUploads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginalUploads")
            .field("stall", &self.inner.stall)
            .field("response", &self.inner.response)
            .finish_non_exhaustive()
    }
}

/// The defaults, for a gateway that was not given the configured uploads.
static DEFAULT_UPLOADS: LazyLock<OriginalUploads> = LazyLock::new(|| {
    OriginalUploads::new(&axon_core::MediaConfig::default())
        .expect("the HTTP client for media uploads builds with the default TLS backend")
});

impl Default for OriginalUploads {
    fn default() -> Self {
        DEFAULT_UPLOADS.clone()
    }
}

impl OriginalUploads {
    /// From `media.max_concurrent_upstream_uploads`,
    /// `media.upstream_upload_stall_timeout_secs` and
    /// `media.upstream_upload_response_timeout_secs`, which
    /// [`MediaConfig::validate`](axon_core::MediaConfig::validate) has checked
    /// are positive.
    pub fn new(config: &axon_core::MediaConfig) -> Result<Self, reqwest::Error> {
        Self::with_limits(
            config.max_concurrent_upstream_uploads,
            Duration::from_secs(config.upstream_upload_stall_timeout_secs),
            Duration::from_secs(config.upstream_upload_response_timeout_secs),
        )
    }

    pub(crate) fn with_limits(
        max_concurrent: usize,
        stall: Duration,
        response: Duration,
    ) -> Result<Self, reqwest::Error> {
        // The SDK's production TLS settings, as the preview transport uses,
        // with no redirects: a redirected POST would lose or replay its body.
        // No whole-request timeout: the watchdog bounds progress instead.
        let http = reqwest::Client::builder()
            .user_agent(crate::client::user_agent())
            .min_tls_version(reqwest::tls::Version::TLS_1_2)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        Ok(Self {
            inner: Arc::new(Inner {
                http,
                permits: Arc::new(Semaphore::new(max_concurrent)),
                stall,
                response,
            }),
        })
    }

    /// Upload `original` to `client`'s homeserver: as ciphertext when
    /// `encrypted`, with no filename, and otherwise as `content_type` with
    /// `filename`. Waits for one of the process's upload slots first.
    ///
    /// Sent once: a failed upload is not retried, apart from one resend after
    /// the homeserver rejects an expired access token and the SDK refreshes
    /// it, which reads the file again with a fresh key. A `413` is reported to
    /// `refusals`.
    pub(crate) async fn upload(
        &self,
        client: &Client,
        original: &Original,
        content_type: &mime::Mime,
        filename: &str,
        encrypted: bool,
        refusals: &UploadRefusals,
    ) -> Result<MediaSource, GatewayError> {
        let started = std::time::Instant::now();
        let permit = Arc::new(
            self.inner
                .permits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| GatewayError::NotConnected("media uploads are closed".to_owned()))?,
        );
        let waited_ms = started.elapsed().as_millis();
        let mut refreshed = false;
        loop {
            let attempt = Attempt {
                http: &self.inner.http,
                stall: self.inner.stall,
                response: self.inner.response,
                original,
                encrypted,
            };
            match attempt
                .run(client, content_type, filename, permit.clone())
                .await
            {
                Ok(source) => {
                    tracing::debug!(
                        size_bytes = original.len,
                        encrypted,
                        waited_ms,
                        elapsed_ms = started.elapsed().as_millis(),
                        "media original uploaded"
                    );
                    return Ok(source);
                }
                Err(Failure::UnknownToken) if !refreshed => {
                    // A MAS-issued token (ADR 0097) may simply have expired:
                    // refresh once and upload again, as the SDK would.
                    refreshed = true;
                    client.refresh_access_token().await.map_err(|e| match e {
                        RefreshTokenError::RefreshTokenRequired => GatewayError::Upstream(
                            "homeserver rejected the access token (M_UNKNOWN_TOKEN), \
                                 and the session has no refresh token"
                                .to_owned(),
                        ),
                        e => GatewayError::Upstream(format!("access token refresh failed: {e}")),
                    })?;
                }
                Err(failure) => {
                    let error = failure.into_error(refusals);
                    tracing::warn!(
                        size_bytes = original.len,
                        encrypted,
                        elapsed_ms = started.elapsed().as_millis(),
                        error_kind = error_kind(&error),
                        "media original upload failed"
                    );
                    return Err(error);
                }
            }
        }
    }
}

/// The file a send uploads and its length.
pub(crate) struct Original {
    source: Source,
    len: u64,
}

#[derive(Clone)]
enum Source {
    /// A claimed staging file, read in place. The producer holds its lease.
    File(StagedFile),
    /// Bytes already in memory.
    Memory(Bytes),
}

impl Original {
    /// A staged file's length is `size_bytes`, checked when it was claimed;
    /// bytes in memory are as long as they are.
    pub(crate) fn new(body: AttachmentBody, size_bytes: u64) -> Self {
        match body {
            AttachmentBody::Staged(file) => Self {
                source: Source::File(file),
                len: size_bytes,
            },
            AttachmentBody::Bytes(bytes) => Self {
                len: bytes.len() as u64,
                source: Source::Memory(Bytes::from(bytes)),
            },
        }
    }
}

/// How one request ended, short of success.
enum Failure {
    /// `401 M_UNKNOWN_TOKEN`: refresh the token and try again.
    UnknownToken,
    /// Anything else.
    Error(GatewayError),
    /// A `413`.
    TooLarge(String),
}

impl Failure {
    fn into_error(self, refusals: &UploadRefusals) -> GatewayError {
        match self {
            Self::UnknownToken => GatewayError::Upstream(
                "homeserver rejected the access token again after a refresh (M_UNKNOWN_TOKEN)"
                    .to_owned(),
            ),
            Self::Error(error) => error,
            Self::TooLarge(message) => {
                refusals.homeserver_refused();
                GatewayError::UploadTooLarge(message)
            }
        }
    }
}

impl From<GatewayError> for Failure {
    fn from(error: GatewayError) -> Self {
        Self::Error(error)
    }
}

fn error_kind(error: &GatewayError) -> &'static str {
    match error {
        GatewayError::Overloaded(_) => "overloaded",
        GatewayError::UploadTooLarge(_) => "upload_too_large",
        GatewayError::Forbidden(_) => "forbidden",
        GatewayError::NotConnected(_) => "not_connected",
        _ => "upload_failed",
    }
}

/// One request of an upload.
struct Attempt<'a> {
    http: &'a reqwest::Client,
    stall: Duration,
    response: Duration,
    original: &'a Original,
    encrypted: bool,
}

impl Attempt<'_> {
    async fn run(
        &self,
        client: &Client,
        content_type: &mime::Mime,
        filename: &str,
        permit: Arc<OwnedSemaphorePermit>,
    ) -> Result<MediaSource, Failure> {
        let len = self.original.len;
        let mut url = upload_url(&client.homeserver()).ok_or_else(|| {
            GatewayError::Invalid("homeserver URL cannot carry a path".to_owned())
        })?;
        let content_type = if self.encrypted {
            // Ciphertext says nothing about the file: no type, no name.
            mime::APPLICATION_OCTET_STREAM.to_string()
        } else {
            url.query_pairs_mut().append_pair("filename", filename);
            content_type.to_string()
        };
        let token = client.access_token().ok_or_else(|| {
            GatewayError::NotConnected("the account has no access token".to_owned())
        })?;

        // Cancelled when this attempt ends, however it ends, including when
        // its future is dropped: the producer then stops after its current
        // chunk, and the body refuses to yield another.
        let cancel = CancellationToken::new();
        let _stop = cancel.clone().drop_guard();
        let (chunks, rx) = mpsc::channel(QUEUED_CHUNKS);
        let (progress, watched) = watch::channel(Progress { done: len == 0 });
        let producer = {
            let (source, encrypted, cancel) =
                (self.original.source.clone(), self.encrypted, cancel.clone());
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                // Held until the producer has stopped, so neither the upload
                // slot nor the staging file is given up under it.
                let _permit = permit;
                produce(
                    source,
                    len,
                    encrypted,
                    &Sender {
                        chunks,
                        cancel,
                        runtime,
                    },
                )
            })
        };
        let body = ChunkBody {
            rx,
            remaining: len,
            progress,
            cancel: cancel.clone(),
        };
        let request = self
            .http
            .post(url)
            .bearer_auth(token)
            .header(CONTENT_TYPE, content_type)
            .header(CONTENT_LENGTH, len)
            .body(reqwest::Body::wrap(body));
        let exchange = async {
            let response = request.send().await?;
            let status = response.status();
            Ok::<_, reqwest::Error>((
                status,
                read_bounded_body(response, MAX_RESPONSE_BYTES).await,
            ))
        };
        let outcome = tokio::select! {
            biased;
            outcome = exchange => outcome,
            expired = watchdog(watched.clone(), self.stall, self.response) => {
                cancel.cancel();
                let _ = producer.await;
                return Err(expired.into());
            }
        };
        let sent_whole = watched.borrow().done;

        // Join the producer before deciding anything. Once the transport has
        // taken every byte, it has only its end-of-file read and the hash
        // left, so let it finish; otherwise stop it first.
        if !(sent_whole && matches!(outcome, Ok((status, _)) if status.is_success())) {
            cancel.cancel();
        }
        let produced = producer
            .await
            .map_err(|_| GatewayError::Upstream("the media upload's reader panicked".to_owned()))?;

        // A file that could not be read explains the failure, whatever the
        // transport made of the broken body. A reader that was only stopped
        // explains nothing: the transport or the answer stopped it, and
        // those say what happened.
        let read = match produced {
            Ok(keys) => Some(keys),
            Err(ProduceError::Cancelled) => None,
            Err(ProduceError::Read(error)) => {
                tracing::warn!(error_kind = ?error.kind(), "staged media could not be read");
                return Err(
                    GatewayError::Upstream("staged media could not be read".to_owned()).into(),
                );
            }
            Err(ProduceError::Length) => {
                return Err(GatewayError::Upstream(
                    "staged media is not the length it was staged with".to_owned(),
                )
                .into());
            }
        };
        let (status, body) = match outcome {
            Ok(answer) => answer,
            Err(error) => {
                return Err(GatewayError::Overloaded(format!(
                    "media upload request failed: {}",
                    without_url(error)
                ))
                .into());
            }
        };
        if !status.is_success() {
            return Err(answer_failure(status, body));
        }
        if !sent_whole {
            return Err(GatewayError::Upstream(
                "homeserver answered the media upload before taking all of it".to_owned(),
            )
            .into());
        }
        // The transport took every byte and the answer was a success, so the
        // reader was left to finish.
        let Some(keys) = read else {
            return Err(GatewayError::Upstream("media upload cancelled".to_owned()).into());
        };
        let content_uri = content_uri(body)?;
        Ok(match keys {
            Some(keys) => MediaSource::Encrypted(Box::new(EncryptedFile::new(
                content_uri,
                keys.encryption_info,
                keys.hashes,
            ))),
            None => MediaSource::Plain(content_uri),
        })
    }
}

/// The upload endpoint under `homeserver`, which may have a path of its own.
fn upload_url(homeserver: &Url) -> Option<Url> {
    let mut url = homeserver.clone();
    {
        let mut segments = url.path_segments_mut().ok()?;
        segments.pop_if_empty();
        segments.extend(["_matrix", "media", "v3", "upload"]);
    }
    Some(url)
}

/// A reqwest error's text without its URL, which carries the filename.
fn without_url(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

/// The `content_uri` of a successful answer, which must be a valid MXC URI.
fn content_uri(body: Result<Vec<u8>, BoundedBodyError>) -> Result<OwnedMxcUri, Failure> {
    let body = body.map_err(|e| match e {
        BoundedBodyError::TooLarge => {
            GatewayError::Upstream("homeserver's upload answer is too large".to_owned())
        }
        BoundedBodyError::Transport(e) => GatewayError::Overloaded(format!(
            "homeserver's upload answer failed: {}",
            without_url(e)
        )),
    })?;
    let uri = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|json| json.get("content_uri")?.as_str().map(OwnedMxcUri::from))
        .filter(|uri| uri.validate().is_ok())
        .ok_or_else(|| {
            GatewayError::Upstream("homeserver's upload answer has no valid content_uri".to_owned())
        })?;
    Ok(uri)
}

/// What an error answer means.
fn answer_failure(status: StatusCode, body: Result<Vec<u8>, BoundedBodyError>) -> Failure {
    let errcode = body
        .ok()
        .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
        .and_then(|json| json.get("errcode")?.as_str().map(str::to_owned));
    let named = errcode
        .as_deref()
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    let message = format!("homeserver answered the media upload with {status}{named}");
    match status {
        StatusCode::UNAUTHORIZED if errcode.as_deref() == Some("M_UNKNOWN_TOKEN") => {
            Failure::UnknownToken
        }
        // From the homeserver or a proxy in front of it, whatever the body.
        StatusCode::PAYLOAD_TOO_LARGE => Failure::TooLarge(message),
        StatusCode::FORBIDDEN => GatewayError::Forbidden(message).into(),
        StatusCode::TOO_MANY_REQUESTS => GatewayError::Overloaded(message).into(),
        status if status.is_server_error() => GatewayError::Overloaded(message).into(),
        _ => GatewayError::Upstream(message).into(),
    }
}

/// Whether the transport has taken the whole body.
#[derive(Clone, Copy)]
struct Progress {
    done: bool,
}

/// Fail the upload when the transport takes no bytes for `stall`, or, once it
/// has taken them all, when the answer has not arrived within `response`.
///
/// It runs beside the request rather than inside the body, so it keeps
/// running when the transport stops polling the body. Each nonempty chunk the
/// transport pulls resets it, which measures progress at the HTTP stack:
/// that can lead the peer by the transport's and the socket's buffers.
async fn watchdog(
    mut progress: watch::Receiver<Progress>,
    stall: Duration,
    response: Duration,
) -> GatewayError {
    loop {
        if progress.borrow_and_update().done {
            break;
        }
        match tokio::time::timeout(stall, progress.changed()).await {
            Ok(Ok(())) => {}
            // The transport dropped the body: the request is ending, with an
            // early answer or an error of its own. Bound the wait for it.
            Ok(Err(_)) => break,
            Err(_) => {
                return GatewayError::Overloaded(format!(
                    "the homeserver took none of the media upload for {} s",
                    stall.as_secs()
                ))
            }
        }
    }
    tokio::time::sleep(response).await;
    GatewayError::Overloaded(format!(
        "the homeserver did not answer the media upload within {} s of its last byte",
        response.as_secs()
    ))
}

/// The request body: the producer's chunks, exactly `remaining` bytes long.
struct ChunkBody {
    rx: mpsc::Receiver<Bytes>,
    remaining: u64,
    progress: watch::Sender<Progress>,
    cancel: CancellationToken,
}

impl http_body::Body for ChunkBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.get_mut();
        if this.cancel.is_cancelled() {
            return Poll::Ready(Some(Err(io::Error::other("media upload cancelled"))));
        }
        match this.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => {
                let len = chunk.len() as u64;
                let Some(remaining) = this.remaining.checked_sub(len) else {
                    return Poll::Ready(Some(Err(io::Error::other(
                        "the staged file is longer than its upload",
                    ))));
                };
                this.remaining = remaining;
                if len > 0 {
                    this.progress.send_replace(Progress {
                        done: remaining == 0,
                    });
                }
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            // The producer stopped: at the end, or short of it because it
            // failed or was cancelled.
            Poll::Ready(None) if this.remaining == 0 => Poll::Ready(None),
            Poll::Ready(None) => Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the media upload's reader stopped early",
            )))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// Why the producer stopped short.
#[derive(Debug)]
enum ProduceError {
    /// The attempt ended first.
    Cancelled,
    /// The file could not be opened or read.
    Read(io::Error),
    /// The file was not as long as its upload.
    Length,
}

/// Hands chunks to the body from the producer's blocking thread.
struct Sender {
    chunks: mpsc::Sender<Bytes>,
    cancel: CancellationToken,
    runtime: tokio::runtime::Handle,
}

impl Sender {
    /// Queue `chunk`, waiting while the queue is full, until the attempt ends.
    fn send(&self, chunk: Bytes) -> Result<(), ProduceError> {
        self.runtime.block_on(async {
            tokio::select! {
                sent = self.chunks.send(chunk) => sent.map_err(|_| ProduceError::Cancelled),
                () = self.cancel.cancelled() => Err(ProduceError::Cancelled),
            }
        })
    }
}

/// Read `source` to its end in chunks, encrypting them when `encrypted`, and
/// queue them for the body. Returns the encryption keys and ciphertext hash.
fn produce(
    source: Source,
    len: u64,
    encrypted: bool,
    sender: &Sender,
) -> Result<Option<MediaEncryptionInfo>, ProduceError> {
    let mut reader: Box<dyn Read + Send> = match &source {
        Source::File(file) => {
            Box::new(std::fs::File::open(&file.path).map_err(ProduceError::Read)?)
        }
        Source::Memory(bytes) => Box::new(io::Cursor::new(bytes.clone())),
    };
    if encrypted {
        // A fresh key and IV for every attempt.
        let mut encryptor = AttachmentEncryptor::new(&mut reader);
        pump(&mut encryptor, len, sender)?;
        Ok(Some(encryptor.finish()))
    } else {
        pump(&mut reader, len, sender)?;
        Ok(None)
    }
}

/// Copy exactly `len` bytes from `reader` to `sender`, then check that the
/// reader is at its end.
fn pump(reader: &mut impl Read, len: u64, sender: &Sender) -> Result<(), ProduceError> {
    let mut read = 0u64;
    loop {
        if sender.cancel.is_cancelled() {
            return Err(ProduceError::Cancelled);
        }
        let mut chunk = vec![0; CHUNK_BYTES];
        let filled = fill(reader, &mut chunk).map_err(ProduceError::Read)?;
        if filled == 0 {
            break;
        }
        read += filled as u64;
        if read > len {
            return Err(ProduceError::Length);
        }
        chunk.truncate(filled);
        sender.send(Bytes::from(chunk))?;
    }
    if read != len {
        return Err(ProduceError::Length);
    }
    Ok(())
}

/// Read into `buf` until it is full or the reader ends.
fn fill(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
#[path = "media_upload_tests.rs"]
mod tests;
