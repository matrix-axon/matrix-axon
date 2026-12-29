//! Media proxy endpoint: `GET /v1/media/{account_id}/{server_name}/{media_id}`.
//!
//! The handler reconstructs the `mxc://` URI from the path components, looks up
//! the owning event (to discover the encrypted-file descriptor and the MIME
//! type), delegates the authenticated download-and-cache to the injected
//! [`MediaProxy`], then streams the resulting file back — honoring HTTP range
//! requests and conditional (`If-None-Match`) GETs, with `ETag` /
//! `Accept-Ranges` / `Content-Type` set. The body is raw binary media, not the
//! `{data}` JSON envelope.

use std::io::SeekFrom;
use std::sync::Arc;
use std::time::Duration;

use axon_store::Store;
use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::Utc;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::auth::{AuthedToken, TokenVerifier};
use crate::dto::{MediaEventQuery, StreamTicketDto, ThumbnailQuery};
use crate::linked_events::{names_media, KeptMedia};
use crate::media::{GrowingResource, MediaBody, MediaError, MediaProxy, MediaResource};
use crate::response::{ApiError, ApiResponse};
use crate::stream_tickets::{StreamTicket, StreamTickets, TicketLookup, TICKET_IDLE};

/// Dimension clamp bounds for the thumbnail route — a requested `width`/
/// `height` outside this range is clamped, not rejected (same "clamp, don't
/// 400" convention as the pagination `limit` in `rooms.rs`/`search.rs`).
const MIN_THUMBNAIL_DIMENSION: u32 = 16;
const MAX_THUMBNAIL_DIMENSION: u32 = 1600;

/// Standard sizes a clamped dimension snaps *up* to (never down, so the
/// served thumbnail is never smaller than requested). Two purposes: it bounds
/// how many distinct `(width, height, method)` cache entries a single
/// `mxc_url` can accumulate (an unbounded range would otherwise let a client
/// multiply cache entries per pixel requested), and it mirrors the small
/// preset list a homeserver running with on-demand thumbnailing disabled
/// (e.g. Synapse's default `dynamic_thumbnails: false`) actually serves, so a
/// request is more likely to match a size the homeserver has pre-generated
/// instead of failing against every non-preset size. `MAX_THUMBNAIL_DIMENSION`
/// is included so the clamp's own ceiling is always representable.
const THUMBNAIL_SIZE_BUCKETS: &[u32] = &[32, 96, 320, 640, 800, MAX_THUMBNAIL_DIMENSION];

/// Clamp `requested` into `[MIN_THUMBNAIL_DIMENSION, MAX_THUMBNAIL_DIMENSION]`,
/// then snap up to the smallest [`THUMBNAIL_SIZE_BUCKETS`] entry that still
/// covers it (falling back to the clamp ceiling if none does, which cannot
/// currently happen since the ceiling is itself the last bucket).
fn snap_thumbnail_dimension(requested: u32) -> u32 {
    let clamped = requested.clamp(MIN_THUMBNAIL_DIMENSION, MAX_THUMBNAIL_DIMENSION);
    THUMBNAIL_SIZE_BUCKETS
        .iter()
        .copied()
        .find(|&bucket| bucket >= clamped)
        .unwrap_or(MAX_THUMBNAIL_DIMENSION)
}

/// Return the encrypted-file descriptor whose URL matches the requested MXC.
///
/// Primary encrypted attachments use `content.file`; encrypted thumbnails use
/// `content.info.thumbnail_file`. Plain media and non-matching descriptors
/// return `None`.
fn encrypted_file_for_mxc(content: &Value, mxc_url: &str) -> Option<Value> {
    let candidates = [
        content.get("file"),
        content
            .get("info")
            .and_then(|info| info.get("thumbnail_file")),
    ];

    candidates
        .into_iter()
        .flatten()
        .find_map(|file| {
            (file.get("url").and_then(Value::as_str) == Some(mxc_url)).then(|| file.clone())
        })
        .or_else(|| {
            axon_core::link_preview::preview_for_mxc(content, mxc_url)
                .and_then(|p| axon_core::link_preview::encrypted_preview_file_for_mxc(p, mxc_url))
                .filter(|f| f.get("url").and_then(Value::as_str) == Some(mxc_url))
                .cloned()
        })
}

/// Derive the MIME type to serve from the event content — the authoritative
/// source, since the SDK download does not surface a `Content-Type`.
///
/// A primary attachment (matched via `content.url` or `content.file.url`) uses
/// `content.info.mimetype`; a thumbnail (matched via `content.info.
/// thumbnail_url` or `content.info.thumbnail_file.url`) uses
/// `content.info.thumbnail_info.mimetype`. The value is sender-controlled, so
/// it is sanitized (against header injection) *and* restricted to an
/// inline-safe allowlist (see [`is_inline_safe`]): anything unusable or not
/// inline-safe falls back to `application/octet-stream`. Combined with the
/// `X-Content-Type-Options: nosniff` header the handler always sets, this
/// prevents a hostile attachment declaring `text/html` / `image/svg+xml` from
/// being rendered as active content by a browser-based client.
fn content_type_for_mxc(content: &Value, mxc_url: &str) -> String {
    let info = content.get("info");

    let primary_url = content.get("url").and_then(Value::as_str).or_else(|| {
        content
            .get("file")
            .and_then(|f| f.get("url"))
            .and_then(Value::as_str)
    });
    let thumbnail_url = info
        .and_then(|i| i.get("thumbnail_url"))
        .and_then(Value::as_str)
        .or_else(|| {
            info.and_then(|i| i.get("thumbnail_file"))
                .and_then(|f| f.get("url"))
                .and_then(Value::as_str)
        });

    let raw = if primary_url == Some(mxc_url) {
        info.and_then(|i| i.get("mimetype")).and_then(Value::as_str)
    } else if thumbnail_url == Some(mxc_url) {
        info.and_then(|i| i.get("thumbnail_info"))
            .and_then(|ti| ti.get("mimetype"))
            .and_then(Value::as_str)
    } else {
        axon_core::link_preview::preview_for_mxc(content, mxc_url)
            .and_then(|p| p.get("og:image:type"))
            .and_then(Value::as_str)
    };

    raw.and_then(sanitize_mime)
        .filter(|mime| is_inline_safe(mime))
        .unwrap_or_else(|| "application/octet-stream".to_owned())
}

/// Whether a sanitized MIME type is safe to serve with its declared type for
/// inline rendering. Only images (excluding SVG, which can carry script), audio,
/// and video are allowed through; everything else (`text/html`, `image/svg+xml`,
/// `application/javascript`, `application/pdf`, …) is downgraded to
/// `application/octet-stream` so a client cannot be tricked into executing
/// attacker-supplied active content.
fn is_inline_safe(mime: &str) -> bool {
    if mime == "image/svg+xml" {
        return false;
    }
    mime.starts_with("image/") || mime.starts_with("audio/") || mime.starts_with("video/")
}

/// The MIME essence of a declared type, lowercased: its `type/subtype`, with
/// any parameters dropped. Only a well-formed `type/subtype` token is
/// accepted, guarding against header injection from hostile event content,
/// and parameters are never served. Returns `None` for anything unusable so
/// the caller falls back to `application/octet-stream`.
///
/// A parameterized type is an ordinary declaration: Axon itself sends
/// `audio/ogg; codecs=opus` as declared (ADR 0142 section 1), and so do
/// bridges. Rejecting it would serve that audio as a download and refuse it a
/// stream ticket. MIME types are case-insensitive, so `Video/MP4` is
/// `video/mp4`, and the inline-safe and streaming checks see one spelling.
fn sanitize_mime(raw: &str) -> Option<String> {
    if raw.len() > 255 {
        return None;
    }
    let essence = raw.split(';').next()?.trim();
    if essence.is_empty() {
        return None;
    }
    let (ty, subtype) = essence.split_once('/')?;
    let is_token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'!' | b'#' | b'$' | b'&' | b'-' | b'^' | b'_' | b'.' | b'+'
                    )
            })
    };
    (is_token(ty) && is_token(subtype)).then(|| format!("{ty}/{subtype}").to_ascii_lowercase())
}

/// The outcome of interpreting a `Range` header against a known content length.
#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    /// No (or an ignorable/malformed) range — serve the full body with `200`.
    Full,
    /// A single satisfiable byte range (inclusive) — serve `206`.
    Satisfiable { start: u64, end: u64 },
    /// A syntactically valid range that falls outside the content — serve `416`.
    Unsatisfiable,
}

/// Parse a single-range `Range: bytes=…` header against `len`.
///
/// Per RFC 7233 a malformed or unsupported (e.g. multi-range) header is ignored
/// (→ full body); a well-formed range wholly outside the content is
/// unsatisfiable (→ `416`).
fn parse_range(header: Option<&str>, len: u64) -> RangeSpec {
    let Some(raw) = header else {
        return RangeSpec::Full;
    };
    let Some(spec) = raw.strip_prefix("bytes=") else {
        return RangeSpec::Full; // unknown unit → ignore
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeSpec::Full; // multi-range unsupported → serve full
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return RangeSpec::Full;
    };

    if start_s.is_empty() {
        // Suffix range: bytes=-N → final N bytes.
        return match end_s.parse::<u64>() {
            Ok(0) => RangeSpec::Unsatisfiable,
            Ok(n) if len == 0 => {
                let _ = n;
                RangeSpec::Unsatisfiable
            }
            Ok(n) => {
                let n = n.min(len);
                RangeSpec::Satisfiable {
                    start: len - n,
                    end: len - 1,
                }
            }
            Err(_) => RangeSpec::Full,
        };
    }

    let Ok(start) = start_s.parse::<u64>() else {
        return RangeSpec::Full;
    };
    if len == 0 || start >= len {
        return RangeSpec::Unsatisfiable;
    }
    let end = if end_s.is_empty() {
        len - 1
    } else {
        match end_s.parse::<u64>() {
            Ok(e) => e.min(len - 1),
            Err(_) => return RangeSpec::Full,
        }
    };
    if end < start {
        return RangeSpec::Full; // invalid range → ignore
    }
    RangeSpec::Satisfiable { start, end }
}

/// Whether an `If-None-Match` header matches our (quoted) entity tag, so the
/// handler can answer `304 Not Modified`.
fn if_none_match_matches(header: Option<&str>, etag_quoted: &str) -> bool {
    let Some(header) = header else {
        return false;
    };
    header
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == etag_quoted)
}

/// Download media
///
/// Proxy an `mxc://` download through the account's homeserver connection.
///
/// The `server_name` and `media_id` path segments form the `mxc://` URI that
/// was embedded in a Matrix event's media descriptor, member avatar, or
/// MSC4027 custom reaction key.
/// The response body is the raw media bytes, streamed from the on-disk cache
/// with range-request and conditional-GET support.
///
/// Video and audio (`video/*`, `audio/*`) are served while they download
/// (ADR 0139): the response starts once the first bytes have arrived, and a
/// range past the downloaded point waits for it. Such a response withholds
/// the object's last 64 KiB until the download has been verified, and is
/// aborted rather than finished if verification fails. When the homeserver
/// declared no length, a request without `Range` gets a `200` with no
/// `Content-Length` or `Accept-Ranges`; a request with `Range` waits up to
/// 10 s for the download to finish, then gets that same `200`.
#[utoipa::path(
    get,
    path = "/v1/media/{account_id}/{server_name}/{media_id}",
    params(
        ("account_id" = Uuid, Path, description = "Axon account whose credentials are used for the download"),
        ("server_name" = String, Path, description = "Server-name component of the MXC URI (the part after `mxc://`)"),
        ("media_id" = String, Path, description = "Media-ID component of the MXC URI"),
        MediaEventQuery,
    ),
    responses(
        (status = 200, description = "Full media bytes. `Content-Type` is derived from the event (inline-safe types only; else `application/octet-stream`), with `X-Content-Type-Options: nosniff`, `Accept-Ranges: bytes`, and `ETag` set."),
        (status = 206, description = "Partial media bytes for a satisfiable `Range` request (with `Content-Range`)."),
        (status = 304, description = "The `If-None-Match` entity tag matched; body omitted."),
        (status = 400, description = "Syntactically invalid MXC URI components, or only one of `room_id` and `event_id`", body = crate::response::ErrorResponse),
        (status = 403, description = "The homeserver denied access to this media object", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found, or media not found on the homeserver", body = crate::response::ErrorResponse),
        (status = 413, description = "The media object exceeds the configured size limit: `max_object_bytes`, or `max_stream_bytes` for video and audio", body = crate::response::ErrorResponse),
        (status = 416, description = "The requested `Range` is not satisfiable (with `Content-Range: bytes */len`).", body = crate::response::ErrorResponse),
        (status = 422, description = "The encrypted attachment arrived intact but could not be decrypted (`media_undecryptable`). Terminal — retrying will not help. For video and audio, which stream before their hash is checked, a hash mismatch instead aborts the response before its last 64 KiB, and the next request gets this `422`.", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal media-metadata lookup failure", body = crate::response::ErrorResponse),
        (status = 502, description = "The homeserver was unreachable or returned an error", body = crate::response::ErrorResponse),
        (status = 503, description = "The account's homeserver connection is not currently established, or a video or audio stream could not start yet (no stream slot or upstream answer within `fetch_timeout_secs`, or no cache room beside other streams). Retryable; a stream that could not start carries `Retry-After`.", body = crate::response::ErrorResponse),
    ),
    tag = "media",
)]
pub async fn get_media(
    State(proxy): State<Arc<dyn MediaProxy>>,
    State(store): State<Store>,
    State(kept): State<Arc<KeptMedia>>,
    Path((account_id, server_name, media_id)): Path<(Uuid, String, String)>,
    crate::extract::Query(scope): crate::extract::Query<MediaEventQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mxc_url = format!("mxc://{server_name}/{media_id}");

    let (content, raster_only) =
        resolve_scoped_media_content(&store, &kept, account_id, &mxc_url, scope).await?;

    serve_resolved(
        proxy.as_ref(),
        account_id,
        &mxc_url,
        content,
        raster_only,
        &headers,
        "get_media",
    )
    .await
}

/// Serve `mxc_url` once its owning content has been resolved and checked:
/// the shared second half of [`get_media`] and the stream-ticket route, so
/// the two answer conditional and ranged requests identically. `route` names
/// the caller in the log.
async fn serve_resolved(
    proxy: &dyn MediaProxy,
    account_id: Uuid,
    mxc_url: &str,
    content: Value,
    raster_only: bool,
    headers: &HeaderMap,
    route: &'static str,
) -> Result<Response, ApiError> {
    let encrypted_file = encrypted_file_for_mxc(&content, mxc_url);

    // Conditional GET: the entity tag is content-addressed (a hash of the MXC
    // URI, and of the descriptor that decrypts it, since another descriptor
    // yields other bytes) and needs no download, so answer `304` *before*
    // fetching. This is safe here because the caller's fail-closed event checks
    // have already passed (the event exists and is decrypted), so a matching
    // tag means the client already holds the current bytes.
    let etag = format!("\"{}\"", proxy.etag(mxc_url, encrypted_file.as_ref()));
    let if_none_match = header_str(headers, header::IF_NONE_MATCH);
    if if_none_match_matches(if_none_match.as_deref(), &etag) {
        return Ok(not_modified(&etag));
    }

    let content_type = content_type_for_mxc(&content, mxc_url);
    let range = header_str(headers, header::RANGE);

    // Video and audio stream from the homeserver as they arrive (ADR 0139).
    // `raster_only` media carries no trusted type and is never one of them.
    if !raster_only && is_streamed_type(&content_type) {
        let body = proxy
            .get_media_stream(account_id, mxc_url, encrypted_file)
            .await
            .map_err(|err| log_and_convert_media_error(account_id, mxc_url, route, err))?;
        return match body {
            MediaBody::Complete(resource) => {
                serve_media(account_id, resource, content_type, range, etag).await
            }
            MediaBody::Growing(media) => {
                serve_growing(account_id, mxc_url, route, media, content_type, range, etag).await
            }
        };
    }

    let mut resource = proxy
        .get_media(account_id, mxc_url, encrypted_file)
        .await
        .map_err(|err| log_and_convert_media_error(account_id, mxc_url, route, err))?;

    // Image references without trusted MIME metadata use safe raster magic.
    // HTML/SVG and unrecognized objects keep the octet-stream/nosniff fallback.
    let content_type = if raster_only {
        correct_image_content_type(&mut resource, content_type).await
    } else {
        content_type
    };

    serve_media(account_id, resource, content_type, range, etag).await
}

/// Where a stream ticket's path starts. The request log records this prefix
/// and never what follows it (ADR 0139 section 5).
pub(crate) const MEDIA_STREAM_PREFIX: &str = "/v1/media-stream/";

/// The served type of an object that may have a stream ticket, or a `400`:
/// only video and audio from an owning event. Raster-only references carry no
/// trusted MIME type and cannot mint a stream ticket.
fn ticketable_content_type(
    content: &Value,
    mxc_url: &str,
    raster_only: bool,
) -> Result<String, ApiError> {
    let content_type = content_type_for_mxc(content, mxc_url);
    if raster_only || !is_streamed_type(&content_type) {
        return Err(ApiError::bad_request(
            "stream tickets are issued only for video and audio",
        ));
    }
    Ok(content_type)
}

/// Issue a stream ticket
///
/// Issue a URL that serves one video or audio object without a bearer header,
/// for a `<video>` or `<audio>` element to load (ADR 0139 section 5). The
/// object is checked exactly as `GET /v1/media/{account_id}/{server_name}/{media_id}`
/// checks it without `room_id` and `event_id`: the account, the stored event
/// that owns the URI, and the type that route would serve it as.
///
/// The ticket works only while the bearer token that issued it would, and
/// only while the owning event is still stored with its content. Both are
/// checked when each request starts, so a response already streaming when the
/// token is revoked runs to its end, as a bearer-authenticated media response
/// does. It is held in memory, so a restart ends it. One credential session holds at most 32 live
/// tickets, across the access tokens an OAuth refresh mints; issuing another
/// ends that session's least recently used one.
#[utoipa::path(
    post,
    path = "/v1/media/{account_id}/{server_name}/{media_id}/stream-ticket",
    params(
        ("account_id" = Uuid, Path, description = "Axon account whose credentials are used for the download"),
        ("server_name" = String, Path, description = "Server-name component of the MXC URI (the part after `mxc://`)"),
        ("media_id" = String, Path, description = "Media-ID component of the MXC URI"),
    ),
    responses(
        (status = 200, description = "The ticket's path and expiry", body = ApiResponse<StreamTicketDto>),
        (status = 400, description = "The object would not be served as `video/*` or `audio/*`", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found, no stored event owns this media, or that event is redacted or not yet decrypted", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal media-metadata lookup failure", body = crate::response::ErrorResponse),
    ),
    tag = "media",
)]
pub async fn create_stream_ticket(
    State(store): State<Store>,
    State(tickets): State<Arc<StreamTickets>>,
    Extension(token): Extension<AuthedToken>,
    Path((account_id, server_name, media_id)): Path<(Uuid, String, String)>,
) -> Result<ApiResponse<StreamTicketDto>, ApiError> {
    let mxc_url = format!("mxc://{server_name}/{media_id}");

    let (content, raster_only) = resolve_media_content(&store, account_id, &mxc_url).await?;
    ticketable_content_type(&content, &mxc_url, raster_only)?;

    let idle_expiry = Utc::now()
        + chrono::Duration::from_std(TICKET_IDLE).expect("the idle expiry fits a chrono duration");
    let expires_at = token
        .expires_at
        .map_or(idle_expiry, |token_expiry| token_expiry.min(idle_expiry));
    tracing::info!(
        %account_id,
        mxc = %mxc_url,
        token_id = %token.id,
        session_id = %token.session_id,
        "stream ticket issued"
    );
    let ticket = tickets.issue(StreamTicket {
        account_id,
        mxc_url,
        token_id: token.id,
        session_id: token.session_id,
    });
    Ok(ApiResponse::new(StreamTicketDto {
        path: format!("{MEDIA_STREAM_PREFIX}{ticket}"),
        expires_at: expires_at.to_rfc3339(),
    }))
}

/// Stream media by ticket
///
/// Serve the object a stream ticket was issued for, exactly as
/// `GET /v1/media/{account_id}/{server_name}/{media_id}` serves it, ranges
/// and all. The ticket in the path stands in for the bearer token, so this
/// route takes no `Authorization` header (ADR 0139 section 5).
///
/// Every request re-checks the ticket when it starts: it must be live, the
/// token that issued it unrevoked and unexpired, and the owning event still
/// stored with its content. A response already streaming when the token is
/// revoked runs to its end, as a bearer-authenticated media response does.
/// Only a request served without error counts as a use of the ticket, which
/// restarts its 30-minute idle expiry.
///
/// Every response under `/v1/media-stream/`, errors included, carries
/// `Cache-Control: private, no-store` and `Referrer-Policy: no-referrer`.
#[utoipa::path(
    get,
    path = "/v1/media-stream/{ticket}",
    params(
        ("ticket" = String, Path, description = "The ticket from `POST .../stream-ticket`. A credential: keep it out of logs"),
    ),
    responses(
        (status = 200, description = "Full media bytes, with the headers `GET /v1/media/...` sends, plus `Cache-Control: private, no-store` and `Referrer-Policy: no-referrer`. When the homeserver declared no length and the download is still running, the body is chunked with no `Content-Length` or `Accept-Ranges`."),
        (status = 206, description = "Partial media bytes for a satisfiable `Range` request (with `Content-Range`)."),
        (status = 304, description = "The `If-None-Match` entity tag matched; body omitted."),
        (status = 400, description = "The object would no longer be served as `video/*` or `audio/*`", body = crate::response::ErrorResponse),
        (status = 403, description = "The homeserver denied access to this media object", body = crate::response::ErrorResponse),
        (status = 404, description = "The ticket is unknown or expired, the server restarted, or the token that issued it was revoked or expired; or the account or the owning event is gone, or the event was redacted. Ask for a new ticket.", body = crate::response::ErrorResponse),
        (status = 413, description = "The media object exceeds `max_stream_bytes`", body = crate::response::ErrorResponse),
        (status = 416, description = "The requested `Range` is not satisfiable (with `Content-Range: bytes */len`).", body = crate::response::ErrorResponse),
        (status = 422, description = "The encrypted attachment could not be decrypted (`media_undecryptable`). Terminal, as on `GET /v1/media/...`.", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal lookup failure", body = crate::response::ErrorResponse),
        (status = 502, description = "The homeserver was unreachable or returned an error", body = crate::response::ErrorResponse),
        (status = 503, description = "The account's homeserver connection is not established, or the stream could not start yet. Retryable.", body = crate::response::ErrorResponse),
    ),
    security(),
    tag = "media",
)]
pub async fn get_media_stream(
    State(proxy): State<Arc<dyn MediaProxy>>,
    State(store): State<Store>,
    State(tickets): State<Arc<StreamTickets>>,
    State(verifier): State<Arc<dyn TokenVerifier>>,
    key: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    // One answer for every way a ticket fails, and none that repeats it: a
    // path rejection's text would quote the segment.
    let Ok(Path(key)) = key else {
        return Err(ticket_gone());
    };
    let ticket = match tickets.lookup(&key) {
        TicketLookup::Live(ticket) => ticket,
        TicketLookup::Expired(ticket) => {
            tracing::debug!(
                account_id = %ticket.account_id,
                token_id = %ticket.token_id,
                session_id = %ticket.session_id,
                "stream ticket refused: it expired"
            );
            return Err(ticket_gone());
        }
        TicketLookup::Unknown => {
            tracing::debug!(
                "stream ticket refused: unknown (never issued, issued before a restart, \
                 evicted, or expired)"
            );
            return Err(ticket_gone());
        }
    };
    if !verifier.is_live(ticket.token_id).await? {
        tickets.forget(&key);
        tracing::info!(
            account_id = %ticket.account_id,
            token_id = %ticket.token_id,
            session_id = %ticket.session_id,
            "stream ticket refused: its token is revoked or expired"
        );
        return Err(ticket_gone());
    }

    let (content, raster_only) =
        resolve_media_content(&store, ticket.account_id, &ticket.mxc_url).await?;
    ticketable_content_type(&content, &ticket.mxc_url, raster_only)?;
    let response = serve_resolved(
        proxy.as_ref(),
        ticket.account_id,
        &ticket.mxc_url,
        content,
        raster_only,
        &headers,
        "media_stream",
    )
    .await?;
    tickets.touch(&key);
    Ok(response)
}

/// The answer for every ticket that fails. A deeper path under
/// `/v1/media-stream/` is an unknown ticket too: the route's wildcard sends it
/// here, so it gets this route's headers rather than the bearer-gated `/v1`
/// catch-all's `401`.
fn ticket_gone() -> ApiError {
    ApiError::not_found("stream ticket is unknown or expired")
}

/// Add the stream-ticket route's own headers to every response it gives,
/// errors included. `no-store` keeps an encrypted attachment's plaintext out
/// of the browser's disk cache; `no-referrer` keeps the ticket out of any
/// request the media might trigger.
pub async fn stream_ticket_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Whether a served type streams from the homeserver as it arrives (ADR 0139
/// section 2). Only video and audio: a damaged frame is the worst a decoder
/// makes of bytes served before their hash check, which images and documents
/// do not share.
fn is_streamed_type(content_type: &str) -> bool {
    content_type.starts_with("video/") || content_type.starts_with("audio/")
}

/// How long a ranged request waits for an object whose length the homeserver
/// did not declare (ADR 0139 section 3): long enough for a small object to
/// finish, short enough that no player or proxy gives up first.
const UNKNOWN_LENGTH_RANGE_WAIT: Duration = Duration::from_secs(10);

/// Serve an object whose streamed download is still running (ADR 0139
/// section 3).
///
/// With a known length this answers exactly as [`serve_media`] does, and the
/// body follows the download. With the length unknown, a request without
/// `Range` gets a `200` with a chunked body and no `Accept-Ranges`. A request
/// with `Range` first waits up to [`UNKNOWN_LENGTH_RANGE_WAIT`] for the
/// download to finish, then is answered like any other range; past that it
/// gets the same `200`, ignoring the range, which RFC 9110 allows. So every
/// `206` carries a known total length.
async fn serve_growing(
    account_id: Uuid,
    mxc_url: &str,
    route: &'static str,
    mut media: GrowingResource,
    content_type: String,
    range: Option<String>,
    etag: String,
) -> Result<Response, ApiError> {
    let mut len = media.source.known_len();
    if len.is_none() && range.is_some() {
        len = media
            .source
            .wait_for_len(UNKNOWN_LENGTH_RANGE_WAIT)
            .await
            .map_err(|err| log_and_convert_media_error(account_id, mxc_url, route, err))?;
    }

    let Some(len) = len else {
        let body = Body::from_stream(media.source.into_body(0, None));
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::ETAG, &etag)
            .body(body)
            .expect("valid 200 response"));
    };

    match parse_range(range.as_deref(), len) {
        RangeSpec::Unsatisfiable => Ok(range_not_satisfiable(len, &etag)),
        RangeSpec::Satisfiable { start, end } => {
            let body = Body::from_stream(media.source.into_body(start, Some(end + 1)));
            Ok(Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, end - start + 1)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::ETAG, &etag)
                .body(body)
                .expect("valid 206 response"))
        }
        RangeSpec::Full => {
            let body = Body::from_stream(media.source.into_body(0, Some(len)));
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, len)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::ETAG, &etag)
                .body(body)
                .expect("valid 200 response"))
        }
    }
}

/// The `416` for a range outside a `len`-byte object, with the range headers
/// layered over the shared JSON error envelope (advertised by the OpenAPI
/// spec for this status).
fn range_not_satisfiable(len: u64, etag: &str) -> Response {
    let mut response = ApiError::range_not_satisfiable(format!(
        "requested range is not satisfiable for a {len}-byte resource"
    ))
    .into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes */{len}")).expect("valid header value"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(etag).expect("valid header value"),
    );
    response
}

/// Validate a thumbnail request against the resolved event content, producing
/// the [`ThumbnailSpec`](axon_core::media::ThumbnailSpec) to fetch — or a
/// `400` if the media is encrypted (a homeserver can only thumbnail
/// plaintext it can see; see the module-level note on
/// `axon-sync::SdkMediaProxy::download_thumbnail`). Pure — no I/O — so it's
/// unit-testable without a store or homeserver.
fn resolve_thumbnail_spec(
    content: &Value,
    mxc_url: &str,
    query: ThumbnailQuery,
) -> Result<axon_core::media::ThumbnailSpec, ApiError> {
    if encrypted_file_for_mxc(content, mxc_url).is_some() {
        return Err(ApiError::bad_request(format!(
            "cannot generate a homeserver thumbnail of encrypted media: {mxc_url}"
        )));
    }
    let width = snap_thumbnail_dimension(query.width);
    let height = snap_thumbnail_dimension(query.height);
    let method = query
        .method
        .map(axon_core::media::ThumbnailMethod::from)
        .unwrap_or(axon_core::media::ThumbnailMethod::Scale);
    Ok(axon_core::media::ThumbnailSpec {
        width,
        height,
        method,
    })
}

/// Recognize a well-known image format from its leading magic bytes. Used to
/// correct `Content-Type` for homeserver-generated thumbnails and custom
/// reactions without MIME metadata. Thumbnail bytes may have been re-encoded
/// (e.g. PNG to JPEG); reaction bytes may be arbitrary sender-controlled media.
/// Only recognizes formats already in [`is_inline_safe`]'s allowlist, so a
/// positive match is always safe to serve with its own declared type.
fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Correct `declared` (the original's `Content-Type`, from
/// [`content_type_for_mxc`]) by sniffing thumbnail or custom-reaction bytes' magic
/// number — see [`sniff_image_mime`]. Falls back to `declared` unchanged when
/// the bytes don't match a recognized signature (e.g. the homeserver returned
/// a format this function doesn't recognize).
///
/// Reads a few leading bytes and seeks the file back to the start, so it must
/// run before any other read/seek on `resource.file` — in particular, before
/// [`serve_media`], which assumes the cursor starts at `0` for a full-body
/// response.
async fn correct_image_content_type(resource: &mut MediaResource, declared: String) -> String {
    let mut magic = [0u8; 12];
    let n = resource.file.read(&mut magic).await.unwrap_or(0);
    let _ = resource.file.seek(SeekFrom::Start(0)).await;
    sniff_image_mime(&magic[..n])
        .map(str::to_owned)
        .unwrap_or(declared)
}

/// The content that describes `mxc_url`. A preview image an edit added (ADR
/// 0132 section 8) is described by the replacement's `m.new_content`: the
/// fallback carries `[]` for previews, which would hide the image's encrypted
/// descriptor and type. A replacement whose own content names the media, as an
/// attachment, its thumbnail or a preview image, describes it itself, so an
/// edited attachment never loses its descriptor to an `m.new_content` without
/// one.
fn describing_content(content: Value, mxc_url: &str) -> Value {
    let names = |value: &Value| value.as_str() == Some(mxc_url);
    let named_here = names(&content["url"])
        || names(&content["file"]["url"])
        || names(&content["info"]["thumbnail_url"])
        || names(&content["info"]["thumbnail_file"]["url"])
        || axon_core::link_preview::preview_for_mxc(&content, mxc_url).is_some();
    match content.get("m.new_content") {
        Some(new)
            if !named_here
                && content["m.relates_to"]["rel_type"] == "m.replace"
                && new.is_object() =>
        {
            new.clone()
        }
        _ => content,
    }
}

/// Resolve a timeline event describing the MXC or a reference to a raster
/// image. If a matching event's content is unavailable, fail closed because
/// its encryption status cannot be determined. Shared by full downloads,
/// thumbnails and stream tickets.
async fn resolve_media_content(
    store: &Store,
    account_id: Uuid,
    mxc_url: &str,
) -> Result<(Value, bool), ApiError> {
    if let Some(event) = store.get_event_by_mxc_url(account_id, mxc_url).await? {
        // Keep attachment metadata and encrypted descriptors ahead of image references.
        let content = event.content.ok_or_else(|| {
            ApiError::from(MediaError::NotFound(format!(
                "media unavailable (redacted or not yet decrypted): {mxc_url}"
            )))
        })?;
        let raster_only = content["m.relates_to"]["rel_type"] == "m.annotation"
            && content["m.relates_to"]["key"].as_str() == Some(mxc_url);
        return Ok((describing_content(content, mxc_url), raster_only));
    }
    if store
        .room_state_authorizes_avatar(account_id, mxc_url)
        .await?
        || store
            .inline_message_authorizes_media(account_id, mxc_url)
            .await?
        || store
            .image_pack_authorizes_media(account_id, mxc_url)
            .await?
    {
        // These image references authorize the URL alone.
        return Ok((serde_json::json!({}), true));
    }
    Err(ApiError::from(MediaError::NotFound(mxc_url.to_owned())))
}

/// Resolve `mxc_url` for a request, scoped to one event when it names one
/// (ADR 0138 section 4). `room_id` and `event_id` come together or not at
/// all: one alone is a `400`, never a fall back to the unscoped resolution,
/// which would undo the binding the scope exists for.
async fn resolve_scoped_media_content(
    store: &Store,
    kept: &KeptMedia,
    account_id: Uuid,
    mxc_url: &str,
    scope: MediaEventQuery,
) -> Result<(Value, bool), ApiError> {
    match (scope.room_id, scope.event_id) {
        (None, None) => resolve_media_content(store, account_id, mxc_url).await,
        (Some(room_id), Some(event_id)) => {
            let content =
                resolve_event_media_content(store, kept, account_id, &room_id, &event_id, mxc_url)
                    .await?;
            Ok((content, false))
        }
        _ => Err(ApiError::bad_request(
            "room_id and event_id must be given together",
        )),
    }
}

/// Resolve `mxc_url` against one event alone: the stored event when the
/// account has it, as the timeline shows it, and otherwise the media fields the
/// linked-event route kept when it read the event from the homeserver. The
/// event's content must name the URI in `url`, `file`, `info.thumbnail_url` or
/// `info.thumbnail_file`, and the descriptor and MIME type come from it, so no
/// other event naming the same URI can change how it is served. Room and member
/// avatar state events return `404` here. The unscoped route authorizes their
/// images from current room state. Other missing media also returns `404`, which
/// a card answers by reading its event again.
async fn resolve_event_media_content(
    store: &Store,
    kept: &KeptMedia,
    account_id: Uuid,
    room_id: &str,
    event_id: &str,
    mxc_url: &str,
) -> Result<Value, ApiError> {
    let not_found = || ApiError::from(MediaError::NotFound(mxc_url.to_owned()));
    let content = match store.get_event_without_poll(account_id, event_id).await? {
        // `get_event` reads the row as the timeline shows it, its latest valid
        // edit applied, so this is the content the card shows: an edit that
        // names new media serves it, and media it replaced is no longer this
        // event's, as on the kept path.
        Some(row) if row.room_id == room_id && !is_avatar_state_event(&row.event_type) => {
            row.content.ok_or_else(not_found)?
        }
        Some(_) => return Err(not_found()),
        None => kept
            .get(account_id, room_id, event_id)
            .ok_or_else(not_found)?,
    };
    if !names_media(&content, mxc_url) {
        return Err(not_found());
    }
    Ok(content)
}

pub(super) fn is_avatar_state_event(event_type: &str) -> bool {
    matches!(event_type, "m.room.avatar" | "m.room.member")
}

/// Convert a [`MediaProxy`] failure into the response the client sees,
/// logging a `MediaError::Internal` detail (with account/mxc context) first
/// — the `500` body itself is generic, so the real cause must be logged
/// before converting, per the structured-logging convention. `route`
/// disambiguates the full-media and thumbnail call sites in the log. Shared
/// by [`get_media`] and [`get_media_thumbnail`].
fn log_and_convert_media_error(
    account_id: Uuid,
    mxc_url: &str,
    route: &'static str,
    err: MediaError,
) -> ApiError {
    match &err {
        MediaError::Internal(detail) => {
            tracing::error!(%account_id, mxc = %mxc_url, route, error = %detail, "media proxy internal error");
        }
        // The operator's only signal that an attachment is genuinely
        // undecryptable. Before issue #359 this detail went to the client and
        // nowhere else, so a report of "it won't decrypt" left nothing in the
        // log but a bare `502` indistinguishable from a homeserver blip.
        MediaError::Undecryptable(detail) => {
            tracing::warn!(%account_id, mxc = %mxc_url, route, error = %detail, "media could not be decrypted");
        }
        _ => {}
    }
    err.into()
}

/// Download a media thumbnail
///
/// Proxy a homeserver-generated thumbnail of an `mxc://` object through the
/// account's homeserver connection.
///
/// Shares [`get_media`]'s event lookup (via [`resolve_media_content`]) and
/// conditional-GET/range-serving machinery, but resolves a resized variant
/// via [`MediaProxy::get_thumbnail`] instead of the full original, and
/// corrects `Content-Type` by sniffing the returned bytes (see
/// [`correct_image_content_type`]) since a homeserver-regenerated
/// thumbnail may not match the original's declared mimetype. Encrypted media
/// is rejected with `400` before the proxy is ever called — see
/// [`resolve_thumbnail_spec`].
#[utoipa::path(
    get,
    path = "/v1/media/{account_id}/{server_name}/{media_id}/thumbnail",
    params(
        ("account_id" = Uuid, Path, description = "Axon account whose credentials are used for the download"),
        ("server_name" = String, Path, description = "Server-name component of the MXC URI (the part after `mxc://`)"),
        ("media_id" = String, Path, description = "Media-ID component of the MXC URI"),
        ThumbnailQuery,
        MediaEventQuery,
    ),
    responses(
        (status = 200, description = "Thumbnail bytes, generated by the homeserver. `Content-Type` is the original's declared MIME type, corrected by sniffing the returned bytes' magic number if the homeserver re-encoded to a different recognized image format (e.g. a PNG source thumbnailed to JPEG); `X-Content-Type-Options: nosniff`, `Accept-Ranges: bytes`, and `ETag` are set."),
        (status = 206, description = "Partial thumbnail bytes for a satisfiable `Range` request (with `Content-Range`)."),
        (status = 304, description = "The `If-None-Match` entity tag matched; body omitted."),
        (status = 400, description = "Syntactically invalid MXC URI components, only one of `room_id` and `event_id`, or the media is encrypted — a homeserver cannot thumbnail ciphertext it cannot decrypt", body = crate::response::ErrorResponse),
        (status = 403, description = "The homeserver denied access to this media object", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found, or media not found on the homeserver", body = crate::response::ErrorResponse),
        (status = 413, description = "The thumbnail exceeds the configured per-object cache limit", body = crate::response::ErrorResponse),
        (status = 416, description = "The requested `Range` is not satisfiable (with `Content-Range: bytes */len`).", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal media-metadata lookup failure", body = crate::response::ErrorResponse),
        (status = 502, description = "The homeserver was unreachable or returned an error", body = crate::response::ErrorResponse),
        (status = 503, description = "The account's homeserver connection is not currently established", body = crate::response::ErrorResponse),
    ),
    tag = "media",
)]
pub async fn get_media_thumbnail(
    State(proxy): State<Arc<dyn MediaProxy>>,
    State(store): State<Store>,
    State(kept): State<Arc<KeptMedia>>,
    Path((account_id, server_name, media_id)): Path<(Uuid, String, String)>,
    crate::extract::Query(query): crate::extract::Query<ThumbnailQuery>,
    crate::extract::Query(scope): crate::extract::Query<MediaEventQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mxc_url = format!("mxc://{server_name}/{media_id}");

    let (content, _) =
        resolve_scoped_media_content(&store, &kept, account_id, &mxc_url, scope).await?;

    let spec = resolve_thumbnail_spec(&content, &mxc_url, query)?;

    let etag = format!("\"{}\"", proxy.etag_thumbnail(&mxc_url, spec));
    let if_none_match = header_str(&headers, header::IF_NONE_MATCH);
    if if_none_match_matches(if_none_match.as_deref(), &etag) {
        return Ok(not_modified(&etag));
    }

    let declared_content_type = content_type_for_mxc(&content, &mxc_url);

    let mut resource = proxy
        .get_thumbnail(account_id, &mxc_url, spec)
        .await
        .map_err(|err| log_and_convert_media_error(account_id, &mxc_url, "get_thumbnail", err))?;

    // The homeserver may have re-encoded the thumbnail into a different
    // format than the original's declared mimetype — see
    // `correct_image_content_type`'s doc.
    let content_type = correct_image_content_type(&mut resource, declared_content_type).await;

    let range = header_str(&headers, header::RANGE);
    serve_media(account_id, resource, content_type, range, etag).await
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Build a `304 Not Modified` response carrying the entity tag.
fn not_modified(etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, etag)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::empty())
        .expect("valid 304 response")
}

/// Build the media response for an open [`MediaResource`], applying range
/// serving and the standard media headers (`etag` is the already-quoted entity
/// tag). Conditional-GET (`304`) is handled by the caller before fetching.
/// Factored out so it can be unit-tested without a store or homeserver.
async fn serve_media(
    account_id: Uuid,
    mut resource: MediaResource,
    content_type: String,
    range: Option<String>,
    etag: String,
) -> Result<Response, ApiError> {
    match parse_range(range.as_deref(), resource.len) {
        RangeSpec::Unsatisfiable => Ok(range_not_satisfiable(resource.len, &etag)),

        RangeSpec::Satisfiable { start, end } => {
            resource
                .file
                .seek(SeekFrom::Start(start))
                .await
                .map_err(|e| {
                    tracing::error!(%account_id, error = %e, "media cache seek failed");
                    ApiError::internal()
                })?;
            let length = end - start + 1;
            let body = Body::from_stream(ReaderStream::new(resource.file.take(length)));
            Ok(Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, length)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", resource.len),
                )
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::ETAG, &etag)
                .body(body)
                .expect("valid 206 response"))
        }

        RangeSpec::Full => {
            let body = Body::from_stream(ReaderStream::new(resource.file));
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, resource.len)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .header(header::ETAG, &etag)
                .body(body)
                .expect("valid 200 response"))
        }
    }
    .map(IntoResponse::into_response)
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::json;

    use super::*;
    use crate::media::{MediaError, MediaResource};

    /// An edit-added preview image is described by `m.new_content`; an edited
    /// attachment the replacement names itself keeps its own descriptor even
    /// when `m.new_content` lacks one.
    #[test]
    fn a_replacement_uses_new_content_only_for_media_it_does_not_name() {
        let attachment = json!({
            "msgtype": "m.image",
            "body": "* caption",
            "file": {"url": "mxc://example.org/photo", "v": "v2"},
            "info": {"mimetype": "image/png"},
            "m.relates_to": {"rel_type": "m.replace", "event_id": "$original"},
            "m.new_content": {"msgtype": "m.image", "body": "caption"}
        });
        let described = describing_content(attachment.clone(), "mxc://example.org/photo");
        assert_eq!(described, attachment);
        assert_eq!(
            content_type_for_mxc(&described, "mxc://example.org/photo"),
            "image/png"
        );

        let preview = json!({
            "msgtype": "m.text",
            "body": "* https://a.example/",
            "m.url_previews": [],
            "m.relates_to": {"rel_type": "m.replace", "event_id": "$original"},
            "m.new_content": {
                "msgtype": "m.text",
                "body": "https://a.example/",
                "m.url_previews": [{
                    "matrix:matched_url": "https://a.example/",
                    "og:image": "mxc://example.org/thumb",
                    "og:image:type": "image/webp"
                }]
            }
        });
        let described = describing_content(preview.clone(), "mxc://example.org/thumb");
        assert_eq!(described, preview["m.new_content"]);
        assert_eq!(
            content_type_for_mxc(&described, "mxc://example.org/thumb"),
            "image/webp"
        );
    }

    #[test]
    fn selects_primary_encrypted_file_by_url() {
        let content = json!({
            "file": { "url": "mxc://example.org/main", "key": "main" },
            "info": {
                "thumbnail_file": {
                    "url": "mxc://example.org/thumb",
                    "key": "thumb"
                }
            }
        });

        assert_eq!(
            encrypted_file_for_mxc(&content, "mxc://example.org/main")
                .and_then(|file| file.get("key").cloned()),
            Some(json!("main"))
        );
    }

    #[test]
    fn late_received_preview_and_mixed_descriptor_keys_never_fall_back_to_plain_media() {
        for array in ["m.url_previews", "com.beeper.linkpreviews"] {
            let mut cards = vec![serde_json::json!({}); 32];
            cards[0] = serde_json::json!({"og:image":"mxc://example.org/late"});
            cards.push(serde_json::json!({
                "matrix:image:encrypted": {"url":"mxc://example.org/first","v":"v2"},
                "beeper:image:encryption": {"url":"mxc://example.org/late","v":"v2"},
                "og:image:type": "image/png"
            }));
            let mut content = serde_json::json!({});
            content[array] = serde_json::json!(cards);
            for mxc in ["mxc://example.org/first", "mxc://example.org/late"] {
                assert_eq!(encrypted_file_for_mxc(&content, mxc).unwrap()["url"], mxc);
                assert_eq!(content_type_for_mxc(&content, mxc), "image/png");
            }
            content["m.url_previews"] = serde_json::json!([]);
            assert!(encrypted_file_for_mxc(&content, "mxc://example.org/late").is_none());
        }
    }

    #[test]
    fn bundled_preview_mime_and_decryption_descriptor_use_matching_mxc_only() {
        let content = serde_json::json!({"m.url_previews":[
            {"og:image":"mxc://example.org/plain","og:image:type":"image/png"},
            {"matrix:image:encrypted":{"url":"mxc://example.org/cipher","v":"v2"},"og:image:type":"image/webp"}
        ]});
        assert!(encrypted_file_for_mxc(&content, "mxc://example.org/plain").is_none());
        assert_eq!(
            encrypted_file_for_mxc(&content, "mxc://example.org/cipher").unwrap()["v"],
            "v2"
        );
        assert!(encrypted_file_for_mxc(&content, "mxc://example.org/other").is_none());
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/plain"),
            "image/png"
        );
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/cipher"),
            "image/webp"
        );
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/other"),
            "application/octet-stream"
        );
        let hostile = serde_json::json!({"m.url_previews":[{"og:image":"mxc://example.org/x","og:image:type":"image/svg+xml"}]});
        assert_eq!(
            content_type_for_mxc(&hostile, "mxc://example.org/x"),
            "application/octet-stream"
        );
    }

    #[test]
    fn selects_encrypted_thumbnail_by_url() {
        let content = json!({
            "file": { "url": "mxc://example.org/main", "key": "main" },
            "info": {
                "thumbnail_file": {
                    "url": "mxc://example.org/thumb",
                    "key": "thumb"
                }
            }
        });

        assert_eq!(
            encrypted_file_for_mxc(&content, "mxc://example.org/thumb")
                .and_then(|file| file.get("key").cloned()),
            Some(json!("thumb"))
        );
    }

    #[test]
    fn resolve_thumbnail_spec_rejects_encrypted_media() {
        let content = json!({
            "file": { "url": "mxc://example.org/main", "key": "main" }
        });
        let query = ThumbnailQuery {
            width: 64,
            height: 64,
            method: None,
        };
        let err = resolve_thumbnail_spec(&content, "mxc://example.org/main", query).unwrap_err();
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn resolve_thumbnail_spec_clamps_and_snaps_dimensions() {
        let content = json!({ "url": "mxc://example.org/main" });
        let query = ThumbnailQuery {
            width: 1,
            height: 1_000_000,
            method: None,
        };
        let spec = resolve_thumbnail_spec(&content, "mxc://example.org/main", query).unwrap();
        // width=1 clamps up to MIN_THUMBNAIL_DIMENSION (16), then snaps up to
        // the smallest covering bucket (32).
        assert_eq!(spec.width, 32);
        // height=1_000_000 clamps down to MAX_THUMBNAIL_DIMENSION (1600),
        // which is itself the last bucket.
        assert_eq!(spec.height, MAX_THUMBNAIL_DIMENSION);
    }

    #[test]
    fn snap_thumbnail_dimension_snaps_up_to_nearest_bucket() {
        assert_eq!(snap_thumbnail_dimension(1), 32);
        assert_eq!(snap_thumbnail_dimension(32), 32);
        assert_eq!(snap_thumbnail_dimension(33), 96);
        assert_eq!(snap_thumbnail_dimension(96), 96);
        assert_eq!(snap_thumbnail_dimension(321), 640);
    }

    #[test]
    fn snap_thumbnail_dimension_never_undersizes_or_exceeds_the_ceiling() {
        for requested in [1, 16, 32, 100, 321, 801, 1600, 1_000_000] {
            let snapped = snap_thumbnail_dimension(requested);
            assert!(
                snapped >= requested.clamp(MIN_THUMBNAIL_DIMENSION, MAX_THUMBNAIL_DIMENSION),
                "snap({requested}) = {snapped} must never undersize the clamped request"
            );
            assert!(snapped <= MAX_THUMBNAIL_DIMENSION);
        }
    }

    #[test]
    fn sniff_image_mime_recognizes_common_formats() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"\xFF\xD8\xFFrest"), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89arest"), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\x00\x00\x00\x00WEBPrest"),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime(b"not an image"), None);
        assert_eq!(sniff_image_mime(b""), None);
    }

    #[test]
    fn resolve_thumbnail_spec_defaults_method_to_scale() {
        let content = json!({ "url": "mxc://example.org/main" });
        let query = ThumbnailQuery {
            width: 64,
            height: 64,
            method: None,
        };
        let spec = resolve_thumbnail_spec(&content, "mxc://example.org/main", query).unwrap();
        assert_eq!(spec.method, axon_core::media::ThumbnailMethod::Scale);
    }

    #[test]
    fn resolve_thumbnail_spec_honors_explicit_crop() {
        let content = json!({ "url": "mxc://example.org/main" });
        let query = ThumbnailQuery {
            width: 64,
            height: 64,
            method: Some(crate::dto::ThumbnailMethodDto::Crop),
        };
        let spec = resolve_thumbnail_spec(&content, "mxc://example.org/main", query).unwrap();
        assert_eq!(spec.method, axon_core::media::ThumbnailMethod::Crop);
    }

    #[test]
    fn ignores_nonmatching_encrypted_descriptors() {
        let content = json!({
            "file": { "url": "mxc://example.org/other" },
            "info": { "thumbnail_url": "mxc://example.org/plain-thumb" }
        });

        assert!(encrypted_file_for_mxc(&content, "mxc://example.org/plain-thumb").is_none());
    }

    #[test]
    fn content_type_prefers_primary_mimetype() {
        let content = json!({
            "url": "mxc://example.org/main",
            "info": { "mimetype": "image/png" }
        });
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/main"),
            "image/png"
        );
    }

    #[test]
    fn content_type_uses_thumbnail_mimetype_for_thumb() {
        let content = json!({
            "url": "mxc://example.org/main",
            "info": {
                "mimetype": "image/png",
                "thumbnail_url": "mxc://example.org/thumb",
                "thumbnail_info": { "mimetype": "image/jpeg" }
            }
        });
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/thumb"),
            "image/jpeg"
        );
    }

    #[test]
    fn content_type_falls_back_to_octet_stream() {
        let content = json!({ "url": "mxc://example.org/main", "info": {} });
        assert_eq!(
            content_type_for_mxc(&content, "mxc://example.org/main"),
            "application/octet-stream"
        );
    }

    #[test]
    fn content_type_downgrades_active_and_scriptable_types() {
        // A hostile attachment declaring an active/scriptable type is coerced to
        // octet-stream so a browser client can't render it as executable content.
        for dangerous in ["text/html", "image/svg+xml", "application/javascript"] {
            let content =
                json!({ "url": "mxc://example.org/x", "info": { "mimetype": dangerous } });
            assert_eq!(
                content_type_for_mxc(&content, "mxc://example.org/x"),
                "application/octet-stream",
                "{dangerous} must be downgraded"
            );
        }
        // Inline-safe media keeps its type.
        for safe in ["image/png", "audio/ogg", "video/mp4"] {
            let content = json!({ "url": "mxc://example.org/x", "info": { "mimetype": safe } });
            assert_eq!(content_type_for_mxc(&content, "mxc://example.org/x"), safe);
        }
    }

    #[test]
    fn hostile_mimetype_is_rejected() {
        // Header-injection attempt and control characters are refused.
        assert_eq!(sanitize_mime("image/png\r\nSet-Cookie: x"), None);
        assert_eq!(sanitize_mime("not-a-mime"), None);
        assert_eq!(sanitize_mime("image/png"), Some("image/png".to_owned()));
        // Parameters are dropped, never served, whatever they contain.
        assert_eq!(
            sanitize_mime("image/png;\r\nSet-Cookie: x"),
            Some("image/png".to_owned())
        );
        assert_eq!(sanitize_mime("; codecs=opus"), None);
    }

    /// Whatever follows the first `;` is discarded, so no parameter text,
    /// however hostile, changes what is served. The essence is everything
    /// before the first `;`, and `split(';')` need not understand quoting: a
    /// quote is not a token character, so one before the first `;` fails the
    /// essence, and one after it is inside the discarded parameters. Every
    /// combination of up to three hostile pieces is tried after each essence.
    #[test]
    fn hostile_parameter_text_never_changes_the_served_essence() {
        const PIECES: [&str; 12] = [
            ";",
            "\"",
            "\\",
            "=",
            " ",
            "\r\n",
            "\0",
            "codecs=\"a;b\"",
            "Set-Cookie: x",
            "</script>",
            "\u{202e}",
            "é",
        ];
        let mut suffixes = vec![String::new()];
        for _ in 0..3 {
            let longer: Vec<String> = suffixes
                .iter()
                .flat_map(|s| PIECES.iter().map(move |p| format!("{s}{p}")))
                .collect();
            suffixes.extend(longer);
        }
        suffixes.sort();
        suffixes.dedup();
        assert!(suffixes.len() > 1_000, "{}", suffixes.len());

        for (essence, served) in [
            ("audio/ogg", "audio/ogg"),
            ("Video/WebM", "video/webm"),
            ("image/png", "image/png"),
            ("text/html", "application/octet-stream"),
            ("image/svg+xml", "application/octet-stream"),
        ] {
            for suffix in &suffixes {
                let declared = format!("{essence};{suffix}");
                assert_eq!(
                    sanitize_mime(&declared).as_deref(),
                    Some(essence.to_ascii_lowercase().as_str()),
                    "{declared:?}"
                );
                let content = json!({
                    "url": "mxc://example.org/x",
                    "info": { "mimetype": declared },
                });
                assert_eq!(
                    content_type_for_mxc(&content, "mxc://example.org/x"),
                    served,
                    "{declared:?}"
                );
            }
        }

        // A quote or control character inside the essence fails it as a
        // whole. (Surrounding whitespace, a trailing CRLF included, is
        // trimmed; only the validated token is ever served.)
        for broken in [
            "video/\"mp4\"; codecs=x",
            "vid\"eo/mp4;x",
            "video/m\r\np4; x",
            "video /mp4; x",
            "video/; x",
            "/mp4; x",
        ] {
            assert_eq!(sanitize_mime(broken), None, "{broken:?}");
        }
    }

    /// A declared type with parameters, or in another case, is served as its
    /// lowercased essence, so parameterized audio and video stay playable and
    /// stream (ADR 0142 section 1). An unsafe type stays a download however
    /// it is spelled.
    #[test]
    fn content_type_serves_the_essence_of_a_parameterized_or_mixed_case_type() {
        for (declared, served) in [
            ("audio/ogg; codecs=opus", "audio/ogg"),
            ("video/webm; codecs=vp9", "video/webm"),
            ("video/mp4 ; codecs=\"avc1.42E01E\"", "video/mp4"),
            ("Video/MP4", "video/mp4"),
            ("image/png; charset=x", "image/png"),
            ("text/html; charset=utf-8", "application/octet-stream"),
            ("IMAGE/SVG+XML", "application/octet-stream"),
            ("Image/Svg+Xml; charset=utf-8", "application/octet-stream"),
        ] {
            let content = json!({ "url": "mxc://example.org/x", "info": { "mimetype": declared } });
            assert_eq!(
                content_type_for_mxc(&content, "mxc://example.org/x"),
                served,
                "{declared}"
            );
        }
    }

    #[test]
    fn range_parsing_covers_the_cases() {
        assert_eq!(parse_range(None, 100), RangeSpec::Full);
        // A range covering the whole body is still a (satisfiable) range → 206.
        assert_eq!(
            parse_range(Some("bytes=0-99"), 100),
            RangeSpec::Satisfiable { start: 0, end: 99 }
        );
        assert_eq!(
            parse_range(Some("bytes=0-49"), 100),
            RangeSpec::Satisfiable { start: 0, end: 49 }
        );
        // Open-ended.
        assert_eq!(
            parse_range(Some("bytes=50-"), 100),
            RangeSpec::Satisfiable { start: 50, end: 99 }
        );
        // Suffix.
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            RangeSpec::Satisfiable { start: 90, end: 99 }
        );
        // Clamped end.
        assert_eq!(
            parse_range(Some("bytes=0-999"), 100),
            RangeSpec::Satisfiable { start: 0, end: 99 }
        );
        // Out of bounds → unsatisfiable.
        assert_eq!(
            parse_range(Some("bytes=200-300"), 100),
            RangeSpec::Unsatisfiable
        );
        // Multi-range unsupported → full.
        assert_eq!(parse_range(Some("bytes=0-1,2-3"), 100), RangeSpec::Full);
        // Malformed → full.
        assert_eq!(parse_range(Some("chars=0-1"), 100), RangeSpec::Full);
    }

    #[test]
    fn if_none_match_recognizes_star_and_tag() {
        assert!(if_none_match_matches(Some("*"), "\"abc\""));
        assert!(if_none_match_matches(Some("\"abc\""), "\"abc\""));
        assert!(if_none_match_matches(Some("\"x\", \"abc\""), "\"abc\""));
        assert!(if_none_match_matches(Some("W/\"abc\""), "\"abc\""));
        assert!(!if_none_match_matches(Some("\"other\""), "\"abc\""));
        assert!(!if_none_match_matches(None, "\"abc\""));
    }

    async fn resource_from(bytes: &[u8]) -> MediaResource {
        use tokio::io::AsyncWriteExt;
        let dir = std::env::temp_dir().join(format!("axon-media-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("obj");
        let mut f = tokio::fs::File::create(&path).await.unwrap();
        f.write_all(bytes).await.unwrap();
        f.sync_all().await.unwrap();
        drop(f);
        let file = tokio::fs::File::open(&path).await.unwrap();
        let _ = std::fs::remove_file(&path); // fd survives unlink
        MediaResource {
            file,
            len: bytes.len() as u64,
            etag: "unused".to_owned(), // serve_media takes the etag as an argument
        }
    }

    #[tokio::test]
    async fn correct_image_content_type_overrides_on_recognized_signature() {
        let mut resource = resource_from(b"\x89PNG\r\n\x1a\nrest-of-file").await;
        let corrected = correct_image_content_type(&mut resource, "image/jpeg".to_owned()).await;
        assert_eq!(corrected, "image/png");
        // The cursor must be back at the start for the subsequent full-body serve.
        let mut buf = Vec::new();
        resource.file.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"\x89PNG\r\n\x1a\nrest-of-file");
    }

    #[tokio::test]
    async fn correct_image_content_type_falls_back_when_unrecognized() {
        let mut resource = resource_from(b"not an image").await;
        let corrected = correct_image_content_type(&mut resource, "image/png".to_owned()).await;
        assert_eq!(corrected, "image/png");
    }

    #[tokio::test]
    async fn full_response_sets_headers_and_body() {
        let resource = resource_from(b"hello world").await;
        let response = serve_media(
            Uuid::new_v4(),
            resource,
            "image/png".to_owned(),
            None,
            "\"abc\"".to_owned(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        assert_eq!(response.headers()[header::ETAG], "\"abc\"");
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "11");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"hello world");
    }

    #[tokio::test]
    async fn range_request_returns_206_with_content_range() {
        let resource = resource_from(b"0123456789").await;
        let response = serve_media(
            Uuid::new_v4(),
            resource,
            "application/octet-stream".to_owned(),
            Some("bytes=2-5".to_owned()),
            "\"abc\"".to_owned(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-5/10");
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "4");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"2345");
    }

    #[tokio::test]
    async fn not_modified_response_is_304_with_etag() {
        let response = not_modified("\"abc\"");
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG], "\"abc\"");
        assert_eq!(
            response.headers()[header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn unsatisfiable_range_returns_416() {
        let resource = resource_from(b"short").await;
        let response = serve_media(
            Uuid::new_v4(),
            resource,
            "image/png".to_owned(),
            Some("bytes=100-200".to_owned()),
            "\"abc\"".to_owned(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */5");
        assert_eq!(response.headers()[header::ETAG], "\"abc\"");

        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON body");
        assert_eq!(json["error"]["code"], "range_not_satisfiable");
    }

    #[tokio::test]
    async fn media_errors_use_the_shared_json_envelope() {
        let response =
            crate::response::ApiError::from(MediaError::NotFound("media missing".to_owned()))
                .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        let body = to_bytes(response.into_body(), 1024).await.expect("body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("JSON"),
            json!({
                "error": {
                    "code": "not_found",
                    "message": "media missing"
                }
            })
        );
    }
}
