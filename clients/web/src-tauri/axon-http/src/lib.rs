//! The shell's HTTP transport (ADR 0127).
//!
//! `tauri-plugin-http` 2.5 builds a new `reqwest::Client` for every request,
//! so every request paid its own DNS lookup and TCP and TLS handshakes, and
//! networks that cap new connections per device stalled the app. This plugin
//! holds one client for every request instead: HTTP/2 to the server where TLS
//! negotiates it, a keep-alive pool for plain-`http` LAN servers.
//!
//! The command surface mirrors the plugin's lifecycle, so aborts and streamed
//! bodies carry over:
//!
//! - [`send`] registers a request under an id the JavaScript side chose and
//!   resolves with its [`Head`] once headers arrive. The request line and
//!   headers travel percent-encoded JSON in the [`REQUEST_HEADER`] invoke
//!   header, and the body as the raw invoke payload rather than a JSON array
//!   of numbers.
//! - [`read_body`] pulls the next chunk, so `ReadableStream` backpressure still
//!   reaches the socket.
//! - [`open_body`] and [`write_body`] carry a large request body in chunks
//!   instead (ADR 0149): `open_body` reserves it, `send` names its length in
//!   the request line, and `write_body` hands over each chunk, waiting while
//!   the body is full.
//! - [`cancel`] aborts at any stage, and [`drop_body`] releases an unread body.
//! - [`reset`] swaps in a fresh client after resume, and [`stats`] returns the
//!   counters `transport:stats` logs.
//!
//! The plugin also serves the `axon-media` scheme (ADR 0139 § 7, see
//! [`media`]), which proxies stream tickets for `<video>` and `<audio>` on the
//! same pooled client. [`set_media_stream_base`] tells it where the server is.
//! WebKitGTK cannot play a custom scheme, so the Linux shell's media elements
//! load the same proxy from a loopback HTTP server instead
//! ([`media_loopback`], see [`media_loopback`](crate::media_loopback)).
//!
//! Failures reject with `{ kind, detail }` and no free text (see [`error`]).
//! Any `http` or `https` URL is reachable: the authority is unchanged from the
//! plugin's (ADR 0127 § 8, narrowing tracked in issue 893).

mod chunked;
mod client;
mod error;
mod media;
mod media_loopback;
mod media_window;
mod transport;

use percent_encoding::percent_decode_str;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, Url};
use serde::Deserialize;
use tauri::ipc::{InvokeBody, Request, Response};
use tauri::plugin::{Builder, TauriPlugin};
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Manager, RunEvent, Runtime, State, Webview, WindowEvent};

pub use client::{Retries, Stats};
pub use error::{Kind, TransportError};
pub use media::{MediaBase, SCHEME as MEDIA_SCHEME};
pub use media_loopback::Loopback as MediaLoopback;
pub use media_window::MediaWindows;
pub use transport::{Head, Transport};

/// The invoke header that carries a request's line and headers, as
/// `encodeURIComponent(JSON.stringify({ id, method, url, headers }))`.
///
/// A header of its own rather than one invoke header per request header: the
/// IPC adds headers of its own (`Content-Type`, `Tauri-Callback`, and on some
/// platforms the webview's `Origin` and `User-Agent`) that would collide.
pub const REQUEST_HEADER: &str = "axon-http-request";

/// The invoke header that names the request a raw `write_body` chunk belongs
/// to: its id, in decimal.
pub const BODY_HEADER: &str = "axon-http-body";

#[derive(Debug, Deserialize)]
struct RequestLine {
    id: u64,
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// The length of a body the page writes with `write_body` to the slot
    /// `open_body` reserved (ADR 0149 § 3). The invoke then carries no body.
    #[serde(default)]
    length: Option<u64>,
}

/// A `write_body` chunk as JSON: what Android's IPC carries, since it has no
/// raw payload (ADR 0149 § 4).
#[derive(Deserialize)]
struct EncodedChunk {
    id: u64,
    /// Standard base64 with padding. Anything else, a `data:` URL's prefix
    /// among it, is refused rather than decoded into bytes.
    chunk: String,
}

type Result<T> = std::result::Result<T, TransportError>;

fn malformed() -> TransportError {
    TransportError::new(Kind::Other)
}

fn request_line(headers: &HeaderMap) -> Result<RequestLine> {
    let encoded = headers
        .get(REQUEST_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(malformed)?;
    let json = percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| malformed())?;
    serde_json::from_str(&json).map_err(|_| malformed())
}

/// The body, from either IPC path: a raw payload, or a JSON array of numbers
/// where the platform's IPC cannot carry raw bytes. Empty is no body.
fn request_body(body: &InvokeBody) -> Result<Option<Vec<u8>>> {
    let bytes = match body {
        InvokeBody::Raw(bytes) => bytes.clone(),
        InvokeBody::Json(value @ serde_json::Value::Array(_)) => {
            Vec::<u8>::deserialize(value).map_err(|_| malformed())?
        }
        InvokeBody::Json(_) => Vec::new(),
    };
    Ok((!bytes.is_empty()).then_some(bytes))
}

/// A `write_body` chunk and the request it belongs to, from either IPC path:
/// a raw payload with the id in [`BODY_HEADER`], or JSON with the chunk in
/// base64 (ADR 0149 § 4).
fn body_chunk(headers: &HeaderMap, body: &InvokeBody) -> Result<(u64, Vec<u8>)> {
    use base64::Engine as _;
    match body {
        InvokeBody::Raw(bytes) => {
            let id = headers
                .get(BODY_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse().ok())
                .ok_or_else(malformed)?;
            Ok((id, bytes.clone()))
        }
        InvokeBody::Json(value) => {
            let encoded = EncodedChunk::deserialize(value).map_err(|_| malformed())?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded.chunk)
                .map_err(|_| malformed())?;
            Ok((encoded.id, bytes))
        }
    }
}

/// The method as `fetch` normalises it: the six standard names, in any case,
/// become upper case (so `get` is `GET`, not an extension method), and
/// `CONNECT`, `TRACE` and `TRACK` are refused.
fn method(name: &str) -> Result<Method> {
    const NORMALISED: [&str; 6] = ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"];
    const FORBIDDEN: [&str; 3] = ["CONNECT", "TRACE", "TRACK"];
    if FORBIDDEN
        .iter()
        .any(|forbidden| forbidden.eq_ignore_ascii_case(name))
    {
        return Err(malformed());
    }
    let name = NORMALISED
        .into_iter()
        .find(|standard| standard.eq_ignore_ascii_case(name))
        .unwrap_or(name);
    Method::from_bytes(name.as_bytes()).map_err(|_| malformed())
}

/// Headers `fetch` forbids a page to set, which `tauri-plugin-http` drops as
/// well. A webview's `Request` already refuses most of them; the rest would
/// fight hyper's own framing. `Accept-Encoding` is the transport's to choose,
/// so a page's value is dropped: reqwest adds the encodings it can decode,
/// and `Outgoing::build` asks for `identity` on a `Range` request. A page
/// cannot opt out of decoding otherwise; nothing in the web client needs to.
fn is_forbidden(name: &HeaderName) -> bool {
    matches!(
        *name,
        header::ACCEPT_CHARSET
            | header::ACCEPT_ENCODING
            | header::ACCESS_CONTROL_REQUEST_HEADERS
            | header::ACCESS_CONTROL_REQUEST_METHOD
            | header::CONNECTION
            | header::CONTENT_LENGTH
            | header::COOKIE
            | header::DATE
            | header::DNT
            | header::EXPECT
            | header::HOST
            | header::ORIGIN
            | header::REFERER
            | header::SET_COOKIE
            | header::TE
            | header::TRAILER
            | header::TRANSFER_ENCODING
            | header::UPGRADE
            | header::VIA
    ) || name.as_str().starts_with("proxy-")
        || name.as_str().starts_with("sec-")
}

fn outgoing_headers(raw: Vec<(String, String)>, origin: Option<&str>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in raw {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| malformed())?;
        if is_forbidden(&name) {
            continue;
        }
        let value = HeaderValue::from_str(&value).map_err(|_| malformed())?;
        headers.append(name, value);
    }
    // The page's origin, as `tauri-plugin-http` sends it. `url` serialises a
    // `tauri://` origin as the opaque "null", hence the special case.
    if let Some(origin) = origin.and_then(|origin| HeaderValue::from_str(origin).ok()) {
        headers.insert(header::ORIGIN, origin);
    }
    Ok(headers)
}

fn origin_of<R: Runtime>(webview: &Webview<R>) -> Option<String> {
    let url = webview.url().ok()?;
    Some(if url.scheme() == "tauri" {
        "tauri://localhost".to_owned()
    } else {
        url.origin().ascii_serialization()
    })
}

#[tauri::command]
async fn send<R: Runtime>(
    webview: Webview<R>,
    transport: State<'_, Transport>,
    request: Request<'_>,
) -> Result<Head> {
    let line = request_line(request.headers())?;
    let body = request_body(request.body())?;
    let method = method(&line.method)?;
    let url = Url::parse(&line.url).map_err(|_| malformed())?;
    let headers = outgoing_headers(line.headers, origin_of(&webview).as_deref())?;
    let key = (webview.label().to_owned(), line.id);
    let outgoing = transport::Outgoing {
        method,
        url,
        headers,
        body,
    };
    match line.length {
        Some(length) => transport.send_streamed(key, outgoing, length).await,
        None => transport.send(key, outgoing).await,
    }
}

/// Reserve a body of `length` bytes for request `id`, which the page sends
/// with `send` and writes with `write_body` (ADR 0149 § 3). Awaited before
/// either, since invokes are not ordered across the IPC.
#[tauri::command]
fn open_body<R: Runtime>(
    webview: Webview<R>,
    transport: State<'_, Transport>,
    id: u64,
    length: u64,
) -> Result<()> {
    transport.open_body((webview.label().to_owned(), id), length)
}

/// The next chunk of a body `open_body` reserved. `true` once the body has
/// accepted it, after waiting while the body is full; `false` when the
/// request wants no more of it, and its `send` carries the outcome.
#[tauri::command]
async fn write_body<R: Runtime>(
    webview: Webview<R>,
    transport: State<'_, Transport>,
    request: Request<'_>,
) -> Result<bool> {
    let (id, chunk) = body_chunk(request.headers(), request.body())?;
    let key = (webview.label().to_owned(), id);
    transport.write_body(&key, chunk.into()).await
}

/// The next chunk with a trailing `0`, or the single byte `1` at the end of
/// the body: `tauri-plugin-http`'s framing, so a chunk can be empty.
#[tauri::command]
async fn read_body<R: Runtime>(
    webview: Webview<R>,
    transport: State<'_, Transport>,
    id: u64,
) -> Result<Response> {
    let key = (webview.label().to_owned(), id);
    Ok(Response::new(match transport.read_body(&key).await? {
        Some(mut chunk) => {
            chunk.push(0);
            chunk
        }
        None => vec![1],
    }))
}

#[tauri::command]
fn cancel<R: Runtime>(webview: Webview<R>, transport: State<'_, Transport>, id: u64) {
    transport.cancel((webview.label().to_owned(), id));
}

#[tauri::command]
fn drop_body<R: Runtime>(webview: Webview<R>, transport: State<'_, Transport>, id: u64) {
    transport.drop_body(&(webview.label().to_owned(), id));
}

#[tauri::command]
fn reset(transport: State<'_, Transport>) -> Result<()> {
    transport.reset()
}

/// Where the `axon-media` scheme sends ticket requests: the server base the
/// page resolves its ticket paths against. The page calls this before it hands
/// an element a scheme URL, so a server change takes effect with the next
/// ticket.
#[tauri::command]
fn set_media_stream_base(media: State<'_, MediaBase>, base: String) -> Result<()> {
    media.set(&base)
}

/// The prefix a ticket completes into a URL the Linux shell's media
/// elements load: `http://127.0.0.1:<port>/<token>/`, served by a loopback
/// server started on the first call (ADR 0139 § 7, loopback amendment). The
/// page calls `set_media_stream_base` first, as for the scheme. Refused on
/// every other platform, whose players load the `axon-media` scheme.
#[tauri::command]
async fn media_loopback<R: Runtime>(
    app: AppHandle<R>,
    webview: Webview<R>,
    loopback: State<'_, MediaLoopback>,
) -> Result<String> {
    if !media_loopback::serves_on(std::env::consts::OS) {
        return Err(TransportError::new(Kind::Scope));
    }
    let origin = webview.url().ok().and_then(|url| media::page_origin(&url));
    loopback.prefix(app, origin).await
}

#[tauri::command]
fn stats(transport: State<'_, Transport>) -> Stats {
    transport.stats()
}

/// `Axon/<version> (<os>)`, so server and proxy logs can tell the shell from
/// browsers, and from other versions of itself.
fn user_agent(version: &impl std::fmt::Display) -> String {
    format!("Axon/{version} ({})", std::env::consts::OS)
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("axon-http")
        .invoke_handler(tauri::generate_handler![
            send,
            open_body,
            write_body,
            read_body,
            cancel,
            drop_body,
            reset,
            stats,
            set_media_stream_base,
            media_loopback
        ])
        .register_asynchronous_uri_scheme_protocol(media::SCHEME, |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            let origin = app
                .get_webview_window(ctx.webview_label())
                .and_then(|window| window.url().ok())
                .and_then(|url| media::page_origin(&url));
            tauri::async_runtime::spawn(async move {
                let (Some(transport), Some(windows), Some(base)) = (
                    app.try_state::<Transport>(),
                    app.try_state::<MediaWindows>(),
                    app.try_state::<MediaBase>(),
                ) else {
                    return responder.respond(
                        tauri::http::Response::builder()
                            .status(503)
                            .body(Vec::new())
                            .expect("a status and no headers"),
                    );
                };
                let base = base.get();
                let response = media::respond(
                    &transport,
                    &windows,
                    base.clone(),
                    &request,
                    origin.as_deref(),
                )
                .await;
                responder.respond(response);
                media::read_ahead(&transport, &windows, base, &request).await;
            });
        })
        .setup(|app, _api| {
            let options = client::ClientOptions::new(user_agent(&app.package_info().version));
            // Without a cache directory the transport still works, and only
            // forgets between launches which servers speak HTTP/2.
            let store = app
                .path()
                .app_cache_dir()
                .ok()
                .map(|dir| dir.join("axon-http-h2-origins.json"));
            app.manage(Transport::with_store(options, store)?);
            app.manage(MediaBase::default());
            app.manage(MediaWindows::default());
            app.manage(MediaLoopback::default());
            Ok(())
        })
        .on_page_load(|webview, payload| {
            // A reload or navigation leaves no page to read or cancel what the
            // old one had in flight.
            if payload.event() == PageLoadEvent::Started {
                if let Some(transport) = webview.try_state::<Transport>() {
                    transport.forget_webview(webview.label());
                }
                // Nor any use for the media it had read ahead.
                if let Some(windows) = webview.try_state::<MediaWindows>() {
                    windows.clear();
                }
            }
        })
        .on_event(|app, event| {
            // The shell's webviews each fill a window of the same label.
            if let RunEvent::WindowEvent {
                label,
                event: WindowEvent::Destroyed,
                ..
            } = event
            {
                if let Some(transport) = app.try_state::<Transport>() {
                    transport.forget_webview(label);
                }
            }
        })
        .build()
}

#[cfg(test)]
mod media_loopback_tests;
#[cfg(test)]
mod media_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod ipc_tests {
    use super::*;

    #[test]
    fn request_line_is_percent_encoded_json() {
        let mut headers = HeaderMap::new();
        // encodeURIComponent('{"id":7,"method":"PUT","url":"https://h/é","headers":[["x-a","1"]]}')
        headers.insert(
            REQUEST_HEADER,
            HeaderValue::from_static(
                "%7B%22id%22%3A7%2C%22method%22%3A%22PUT%22%2C%22url%22%3A%22https%3A%2F%2Fh%2F%C3%A9%22%2C%22headers%22%3A%5B%5B%22x-a%22%2C%221%22%5D%5D%7D",
            ),
        );
        let line = request_line(&headers).unwrap();
        assert_eq!(line.id, 7);
        assert_eq!(line.method, "PUT");
        assert_eq!(line.url, "https://h/é");
        assert_eq!(line.headers, vec![("x-a".to_owned(), "1".to_owned())]);
        assert_eq!(
            request_line(&HeaderMap::new()).unwrap_err().kind,
            Kind::Other
        );
    }

    #[test]
    fn body_comes_raw_or_as_a_number_array() {
        assert_eq!(
            request_body(&InvokeBody::Raw(vec![1, 2])).unwrap(),
            Some(vec![1, 2])
        );
        assert_eq!(
            request_body(&InvokeBody::Json(serde_json::json!([3, 4]))).unwrap(),
            Some(vec![3, 4])
        );
        assert_eq!(request_body(&InvokeBody::Raw(Vec::new())).unwrap(), None);
        assert_eq!(
            request_body(&InvokeBody::Json(serde_json::json!({}))).unwrap(),
            None
        );
    }

    #[test]
    fn request_line_may_name_a_chunked_body() {
        let line: RequestLine =
            serde_json::from_str(r#"{"id":1,"method":"POST","url":"https://h/","length":5}"#)
                .unwrap();
        assert_eq!(line.length, Some(5));
        let line: RequestLine =
            serde_json::from_str(r#"{"id":1,"method":"GET","url":"https://h/"}"#).unwrap();
        assert_eq!(line.length, None);
    }

    #[test]
    fn a_chunk_comes_raw_or_as_base64_with_the_same_bytes() {
        let mut headers = HeaderMap::new();
        headers.insert(BODY_HEADER, HeaderValue::from_static("7"));
        let raw = body_chunk(&headers, &InvokeBody::Raw(vec![0, 1, 254, 255])).unwrap();
        let encoded = body_chunk(
            &HeaderMap::new(),
            &InvokeBody::Json(serde_json::json!({ "id": 7, "chunk": "AAH+/w==" })),
        )
        .unwrap();
        assert_eq!(raw, (7, vec![0, 1, 254, 255]));
        assert_eq!(encoded, raw);
    }

    #[test]
    fn a_chunk_that_is_not_plain_base64_is_refused() {
        for chunk in [
            // A `data:` URL whose prefix the binding failed to strip.
            "data:application/octet-stream;base64,AAH+/w==",
            // Unpadded, and URL-safe: neither is what `readAsDataURL` makes.
            "AAH+/w",
            "AAH-_w==",
        ] {
            let err = body_chunk(
                &HeaderMap::new(),
                &InvokeBody::Json(serde_json::json!({ "id": 7, "chunk": chunk })),
            )
            .unwrap_err();
            assert_eq!(err.kind, Kind::Other, "{chunk}");
        }
        // A raw chunk names its request in the header, or is refused.
        assert_eq!(
            body_chunk(&HeaderMap::new(), &InvokeBody::Raw(vec![1]))
                .unwrap_err()
                .kind,
            Kind::Other
        );
    }

    #[test]
    fn forbidden_headers_are_dropped_and_origin_is_ours() {
        let headers = outgoing_headers(
            vec![
                ("Authorization".into(), "Bearer t".into()),
                ("Host".into(), "evil".into()),
                ("Origin".into(), "https://evil".into()),
                ("Sec-Fetch-Mode".into(), "cors".into()),
            ],
            Some("tauri://localhost"),
        )
        .unwrap();
        assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer t");
        assert!(headers.get(header::HOST).is_none());
        assert!(headers.get("sec-fetch-mode").is_none());
        assert_eq!(headers.get(header::ORIGIN).unwrap(), "tauri://localhost");
    }

    #[test]
    fn methods_are_normalised_as_fetch_does() {
        assert_eq!(method("get").unwrap(), Method::GET);
        assert_eq!(method("Head").unwrap(), Method::HEAD);
        assert_eq!(method("delete").unwrap(), Method::DELETE);
        // Not one of the six: left as sent, as `fetch` leaves it.
        assert_eq!(method("patch").unwrap().as_str(), "patch");
        assert_eq!(method("PATCH").unwrap(), Method::PATCH);
        for forbidden in ["CONNECT", "trace", "Track"] {
            assert_eq!(method(forbidden).unwrap_err().kind, Kind::Other);
        }
    }

    #[test]
    fn user_agent_names_the_app_version_and_os() {
        let ua = user_agent(&"0.1.18");
        assert!(ua.starts_with("Axon/0.1.18 ("), "{ua}");
    }
}
