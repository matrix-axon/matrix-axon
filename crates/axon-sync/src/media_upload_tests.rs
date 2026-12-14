//! The streamed original upload against loopback stand-ins for the
//! homeserver's media repository.

use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axon_core::{AttachmentBody, StagedFile};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode as Status};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk_base::crypto::{AttachmentDecryptor, MediaEncryptionInfo};
use serde_json::json;

use super::*;

const STALL: Duration = Duration::from_millis(300);
const RESPONSE: Duration = Duration::from_millis(300);

/// What the stand-in saw of one upload.
#[derive(Debug, Default, Clone)]
struct Seen {
    content_type: Option<String>,
    content_length: Option<String>,
    transfer_encoding: Option<String>,
    authorization: Option<String>,
    query: Option<String>,
    body: Vec<u8>,
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// A media repository that stores every upload and answers with `answer`.
async fn repository(
    answer: fn() -> axum::response::Response,
) -> (SocketAddr, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let app = Router::new()
        .route(
            "/_matrix/media/v3/upload",
            post(
                move |State(seen): State<Arc<Mutex<Vec<Seen>>>>,
                      RawQuery(query): RawQuery,
                      headers: HeaderMap,
                      body: axum::body::Bytes| async move {
                    seen.lock().unwrap().push(Seen {
                        content_type: header(&headers, "content-type"),
                        content_length: header(&headers, "content-length"),
                        transfer_encoding: header(&headers, "transfer-encoding"),
                        authorization: header(&headers, "authorization"),
                        query,
                        body: body.to_vec(),
                    });
                    answer()
                },
            ),
        )
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(seen.clone());
    (serve(app).await, seen)
}

fn stored() -> axum::response::Response {
    Json(json!({"content_uri": "mxc://localhost/stored"})).into_response()
}

async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

async fn client(address: SocketAddr) -> Client {
    let client = Client::builder()
        .homeserver_url(format!("http://{address}"))
        .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
        .http_client(reqwest::Client::builder().no_proxy().build().unwrap())
        .build()
        .await
        .unwrap();
    let session = serde_json::from_value::<matrix_sdk::authentication::matrix::MatrixSession>(
        json!({"user_id": "@uploader:localhost", "device_id": "UPLOADER", "access_token": "test-only"}),
    )
    .unwrap();
    client
        .matrix_auth()
        .restore_session(session, matrix_sdk::store::RoomLoadSettings::default())
        .await
        .unwrap();
    client
}

fn uploads(max_concurrent: usize) -> OriginalUploads {
    uploads_over(max_concurrent, false)
}

/// [`uploads`], speaking HTTP/2 without TLS when `h2`.
fn uploads_over(max_concurrent: usize, h2: bool) -> OriginalUploads {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT);
    let http = if h2 {
        http.http2_prior_knowledge()
    } else {
        http
    };
    let http = http.build().unwrap();
    OriginalUploads {
        inner: Arc::new(Inner {
            http,
            permits: Arc::new(Semaphore::new(max_concurrent)),
            stall: STALL,
            response: RESPONSE,
        }),
    }
}

/// Bytes that differ from chunk to chunk, `len` long.
fn sample(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i % 251) as u8 ^ (i / 4096) as u8)
        .collect()
}

/// A staged file holding `bytes`, and a way to see whether its lease is
/// still held.
struct Staged {
    _dir: tempfile::TempDir,
    file: StagedFile,
    readers: tokio::sync::mpsc::Receiver<()>,
}

impl Staged {
    fn new(bytes: &[u8]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
        let (lease, readers) = tokio::sync::mpsc::channel::<()>(1);
        Self {
            _dir: dir,
            file: StagedFile {
                path,
                lease: Arc::new(lease),
            },
            readers,
        }
    }

    fn original(&self, len: u64) -> Original {
        Original::new(AttachmentBody::Staged(self.file.clone()), len)
    }

    /// Wait until every lease but the one this holds has dropped.
    async fn readers_stopped(mut self) {
        drop(self.file);
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.readers.recv().await.is_some() {}
        })
        .await
        .expect("the producer let go of the staged file");
    }
}

async fn upload(
    uploads: &OriginalUploads,
    client: &Client,
    original: &Original,
    encrypted: bool,
) -> Result<MediaSource, GatewayError> {
    uploads
        .upload(
            client,
            original,
            &"video/mp4".parse().unwrap(),
            "clip 1 & 2.mp4",
            encrypted,
            &UploadRefusals::default(),
        )
        .await
}

/// A plaintext original streams from its file exactly as staged, with its
/// length, type and filename, and comes back as the homeserver's MXC URI.
#[tokio::test]
async fn a_plain_original_streams_its_file_with_its_length() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    // Several chunks and a short last one.
    let bytes = sample(3 * CHUNK_BYTES + 1234);
    let staged = Staged::new(&bytes);

    let source = upload(
        &uploads(1),
        &client,
        &staged.original(bytes.len() as u64),
        false,
    )
    .await
    .unwrap();

    let MediaSource::Plain(uri) = source else {
        panic!("a plain upload is a plain source");
    };
    assert_eq!(uri.as_str(), "mxc://localhost/stored");
    let seen = seen.lock().unwrap()[0].clone();
    assert!(seen.body == bytes, "the homeserver got the file as staged");
    assert_eq!(seen.content_length, Some(bytes.len().to_string()));
    assert_eq!(seen.transfer_encoding, None, "not chunked");
    assert_eq!(seen.content_type.as_deref(), Some("video/mp4"));
    assert_eq!(seen.query.as_deref(), Some("filename=clip+1+%26+2.mp4"));
    assert_eq!(seen.authorization.as_deref(), Some("Bearer test-only"));
    staged.readers_stopped().await;
}

/// An encrypted original goes up as AES-CTR ciphertext of the same length,
/// with no type or name, and its descriptor decrypts it back to the file.
#[tokio::test]
async fn an_encrypted_original_decrypts_to_the_staged_file() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let bytes = sample(2 * CHUNK_BYTES + 77);
    let staged = Staged::new(&bytes);

    let source = upload(
        &uploads(1),
        &client,
        &staged.original(bytes.len() as u64),
        true,
    )
    .await
    .unwrap();

    let MediaSource::Encrypted(file) = source else {
        panic!("an encrypted upload is an encrypted source");
    };
    assert_eq!(file.url.as_str(), "mxc://localhost/stored");
    let seen = seen.lock().unwrap()[0].clone();
    assert_eq!(
        seen.content_type.as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(seen.query, None, "ciphertext carries no filename");
    assert_eq!(seen.content_length, Some(bytes.len().to_string()));
    assert!(
        seen.body != bytes,
        "the homeserver never sees the plaintext"
    );

    let info = MediaEncryptionInfo::from(*file);
    let mut ciphertext = std::io::Cursor::new(seen.body);
    let mut decryptor = AttachmentDecryptor::new(&mut ciphertext, info).unwrap();
    let mut plaintext = Vec::new();
    decryptor.read_to_end(&mut plaintext).unwrap();
    assert!(plaintext == bytes, "the descriptor decrypts to the file");
    staged.readers_stopped().await;
}

/// Each attempt encrypts afresh: two uploads of one file get different keys
/// and different ciphertext.
#[tokio::test]
async fn every_encrypted_upload_has_its_own_key() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let bytes = sample(1000);
    let staged = Staged::new(&bytes);
    let uploads = uploads(1);
    let original = staged.original(bytes.len() as u64);

    let first = upload(&uploads, &client, &original, true).await.unwrap();
    let second = upload(&uploads, &client, &original, true).await.unwrap();

    let (MediaSource::Encrypted(first), MediaSource::Encrypted(second)) = (first, second) else {
        panic!("encrypted sources");
    };
    assert_ne!(
        serde_json::to_value(&first.info).unwrap(),
        serde_json::to_value(&second.info).unwrap()
    );
    let seen = seen.lock().unwrap();
    assert!(seen[0].body != seen[1].body);
}

/// Bytes already in memory go through the same path.
#[tokio::test]
async fn bytes_in_memory_upload_the_same_way() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let bytes = sample(CHUNK_BYTES + 1);

    let original = Original::new(AttachmentBody::Bytes(bytes.clone()), 0);
    upload(&uploads(1), &client, &original, false)
        .await
        .unwrap();

    let seen = seen.lock().unwrap()[0].clone();
    assert!(seen.body == bytes);
    assert_eq!(seen.content_length, Some(bytes.len().to_string()));
}

/// An empty file is an empty upload.
#[tokio::test]
async fn an_empty_file_uploads_empty() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let staged = Staged::new(&[]);

    upload(&uploads(1), &client, &staged.original(0), true)
        .await
        .unwrap();

    let seen = seen.lock().unwrap()[0].clone();
    assert!(seen.body.is_empty());
    assert_eq!(seen.content_length.as_deref(), Some("0"));
}

/// A file shorter or longer than the length it was claimed with never
/// becomes a successful upload.
#[tokio::test]
async fn a_file_of_the_wrong_length_fails() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let bytes = sample(CHUNK_BYTES + 10);
    let staged = Staged::new(&bytes);
    let uploads = uploads(1);

    for len in [bytes.len() as u64 + 1, bytes.len() as u64 - 1] {
        let error = upload(&uploads, &client, &staged.original(len), false)
            .await
            .expect_err("a length mismatch fails");
        assert!(
            matches!(
                error,
                GatewayError::Upstream(_) | GatewayError::Overloaded(_)
            ),
            "{error:?}"
        );
    }
    assert!(seen.lock().unwrap().is_empty(), "no upload completed");
    staged.readers_stopped().await;
}

/// A missing file fails as unreadable, before anything is sent.
#[tokio::test]
async fn a_missing_file_fails_as_unreadable() {
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let staged = Staged::new(b"gone");
    std::fs::remove_file(&staged.file.path).unwrap();

    let error = upload(&uploads(1), &client, &staged.original(4), false)
        .await
        .expect_err("an unreadable file fails");
    assert!(
        matches!(&error, GatewayError::Upstream(m) if m.contains("could not be read")),
        "{error:?}"
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// A `413` is the upload being too large, from the homeserver or a proxy,
/// whatever its body.
#[tokio::test]
async fn a_413_is_upload_too_large() {
    let (address, _) =
        repository(|| (Status::PAYLOAD_TOO_LARGE, "<html>too big</html>").into_response()).await;
    let client = client(address).await;
    let error = upload(
        &uploads(1),
        &client,
        &Original::new(AttachmentBody::Bytes(sample(100)), 0),
        false,
    )
    .await
    .expect_err("413 fails");
    assert!(
        matches!(error, GatewayError::UploadTooLarge(_)),
        "{error:?}"
    );
}

/// Load-like answers count as overload (ADR 0122), and others as plain
/// upstream errors. Nothing is retried.
#[tokio::test]
async fn error_answers_map_by_status_and_are_not_retried() {
    for (answer, expected) in [
        (
            (|| (Status::SERVICE_UNAVAILABLE, "down").into_response()) as fn() -> _,
            "overloaded",
        ),
        (
            || {
                (
                    Status::TOO_MANY_REQUESTS,
                    Json(json!({"errcode": "M_LIMIT_EXCEEDED"})),
                )
                    .into_response()
            },
            "overloaded",
        ),
        (
            || (Status::FORBIDDEN, Json(json!({"errcode": "M_FORBIDDEN"}))).into_response(),
            "forbidden",
        ),
        (
            || {
                (
                    Status::TEMPORARY_REDIRECT,
                    [("location", "http://127.0.0.1:9/elsewhere")],
                )
                    .into_response()
            },
            "upload_failed",
        ),
        (
            || Json(json!({"content_uri": "https://not-an-mxc"})).into_response(),
            "upload_failed",
        ),
    ] {
        let (address, seen) = repository(answer).await;
        let client = client(address).await;
        let error = upload(
            &uploads(1),
            &client,
            &Original::new(AttachmentBody::Bytes(sample(100)), 0),
            false,
        )
        .await
        .expect_err("an error answer fails");
        assert_eq!(error_kind(&error), expected, "{error:?}");
        assert_eq!(seen.lock().unwrap().len(), 1, "sent once: {error:?}");
    }
}

/// An expired token is refreshed once and the file read again; a session
/// with no refresh token fails.
#[tokio::test]
async fn an_unknown_token_without_a_refresh_token_fails() {
    let (address, seen) = repository(|| {
        (
            Status::UNAUTHORIZED,
            Json(json!({"errcode": "M_UNKNOWN_TOKEN"})),
        )
            .into_response()
    })
    .await;
    let client = client(address).await;
    let error = upload(
        &uploads(1),
        &client,
        &Original::new(AttachmentBody::Bytes(sample(10)), 0),
        false,
    )
    .await
    .expect_err("no refresh token");
    assert!(
        matches!(&error, GatewayError::Upstream(m) if m.contains("no refresh token")),
        "{error:?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// A homeserver that takes the request and then reads none of its body fails
/// the upload after the stall bound, however long the transfer would have
/// taken, and the producer lets go of the file and the upload slot. Over
/// HTTP/1.1 the socket buffers fill; over HTTP/2 the stream's flow-control
/// window runs out.
#[tokio::test]
async fn a_peer_that_stops_reading_fails_after_the_stall_bound_over_http_1_1() {
    stalls_after_the_bound(false).await;
}

#[tokio::test]
async fn a_peer_that_stops_reading_fails_after_the_stall_bound_over_http_2() {
    stalls_after_the_bound(true).await;
}

async fn stalls_after_the_bound(h2: bool) {
    let app = Router::new().route(
        "/_matrix/media/v3/upload",
        post(|body: axum::body::Body| async move {
            let _unread = body;
            std::future::pending::<()>().await;
            stored()
        }),
    );
    let address = serve(app).await;
    let client = client(address).await;
    // Larger than the socket buffers on both ends, so the transport has to
    // stop taking the body.
    let bytes = sample(64 * 1024 * 1024);
    let staged = Staged::new(&bytes);
    let uploads = uploads_over(1, h2);

    let started = Instant::now();
    let error = upload(
        &uploads,
        &client,
        &staged.original(bytes.len() as u64),
        true,
    )
    .await
    .expect_err("a stalled upload fails");
    assert!(
        matches!(&error, GatewayError::Overloaded(m) if m.contains("took none")),
        "{error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    staged.readers_stopped().await;
    assert_eq!(
        uploads.inner.permits.available_permits(),
        1,
        "the upload slot is free again"
    );
}

/// The homeserver has the response bound from the last byte to answer.
#[tokio::test]
async fn a_homeserver_that_never_answers_fails_after_the_response_bound() {
    let app = Router::new()
        .route(
            "/_matrix/media/v3/upload",
            post(|body: axum::body::Bytes| async move {
                drop(body);
                std::future::pending::<()>().await;
                stored()
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::disable());
    let address = serve(app).await;
    let client = client(address).await;
    let staged = Staged::new(&sample(CHUNK_BYTES * 4));

    let started = Instant::now();
    let error = upload(
        &uploads(1),
        &client,
        &staged.original((CHUNK_BYTES * 4) as u64),
        false,
    )
    .await
    .expect_err("no answer fails");
    assert!(
        matches!(&error, GatewayError::Overloaded(m) if m.contains("did not answer")),
        "{error:?}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= RESPONSE && elapsed < Duration::from_secs(10),
        "{elapsed:?}"
    );
    staged.readers_stopped().await;
}

/// A send whose deadline drops the upload midway stops the producer, which
/// lets go of the file and the slot.
#[tokio::test]
async fn dropping_an_upload_stops_its_producer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let held = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn({
        let held = held.clone();
        async move {
            while let Ok((socket, _)) = listener.accept().await {
                held.lock().unwrap().push(socket);
            }
        }
    });
    let client = client(address).await;
    let bytes = sample(64 * 1024 * 1024);
    let staged = Staged::new(&bytes);
    let uploads = uploads(1);

    let original = staged.original(bytes.len() as u64);
    let cut = tokio::time::timeout(
        Duration::from_millis(100),
        upload(&uploads, &client, &original, false),
    )
    .await;
    assert!(cut.is_err(), "the deadline cut the upload off");
    drop(original);
    staged.readers_stopped().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while uploads.inner.permits.available_permits() != 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the upload slot is free again");
}

/// Uploads past the limit wait for a slot.
#[tokio::test]
async fn uploads_past_the_limit_wait_for_a_slot() {
    let uploads = uploads(1);
    let taken = uploads.inner.permits.clone().acquire_owned().await.unwrap();
    let (address, seen) = repository(stored).await;
    let client = client(address).await;
    let original = Original::new(AttachmentBody::Bytes(sample(10)), 0);

    let waiting = tokio::time::timeout(
        Duration::from_millis(200),
        upload(&uploads, &client, &original, false),
    )
    .await;
    assert!(waiting.is_err(), "no slot, no upload");
    assert!(seen.lock().unwrap().is_empty());

    drop(taken);
    upload(&uploads, &client, &original, false).await.unwrap();
}

#[test]
fn the_upload_url_keeps_the_homeserver_path() {
    let url = upload_url(&Url::parse("https://example.org/matrix/").unwrap()).unwrap();
    assert_eq!(
        url.as_str(),
        "https://example.org/matrix/_matrix/media/v3/upload"
    );
    let url = upload_url(&Url::parse("https://example.org").unwrap()).unwrap();
    assert_eq!(url.as_str(), "https://example.org/_matrix/media/v3/upload");
}

/// A homeserver that answers success before taking the whole body has not
/// stored the file: the upload fails as such, and the producer stops.
#[tokio::test]
async fn an_answer_before_the_whole_body_fails() {
    for h2 in [false, true] {
        let address = if h2 {
            // HTTP/2 ends the stream's body on its own when the answer goes.
            serve(Router::new().route(
                "/_matrix/media/v3/upload",
                post(|body: axum::body::Body| async move {
                    drop(body);
                    stored()
                }),
            ))
            .await
        } else {
            answers_early_over_http_1_1().await
        };
        let client = client(address).await;
        let bytes = sample(64 * 1024 * 1024);
        let staged = Staged::new(&bytes);

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            upload(
                &uploads_over(1, h2),
                &client,
                &staged.original(bytes.len() as u64),
                false,
            ),
        )
        .await
        .expect("an early answer ends the upload");
        let error = result.expect_err("an early answer is not a stored file");
        assert!(
            matches!(
                &error,
                GatewayError::Upstream(message)
                    if message == "homeserver answered the media upload before taking all of it"
            ),
            "h2 {h2}: {error:?}"
        );
        staged.readers_stopped().await;
    }
}

/// An HTTP/1.1 stand-in that answers success once it has the request's
/// headers and then holds the connection without reading on. A server
/// that closed it instead would race its answer against the reset.
async fn answers_early_over_http_1_1() -> SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buffer = [0; 4096];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buffer).await.unwrap();
            assert_ne!(n, 0, "the request ended before its headers");
            head.extend_from_slice(&buffer[..n]);
        }
        let body = r#"{"content_uri":"mxc://localhost/stored"}"#;
        let answer = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
        // Hold the connection open, unread, until the test ends.
        std::future::pending::<()>().await;
    });
    address
}

/// A connection that breaks partway through a file larger than the queue
/// is the transport failing, not the upload being cancelled: it counts as
/// overload, carries the transport's error, and stops the producer.
#[tokio::test]
async fn a_connection_reset_mid_body_is_overload() {
    for h2 in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt as _;
            let (mut stream, _) = listener.accept().await.unwrap();
            // Take the request's start, then close with bytes still unread,
            // which resets the connection. HTTP/2 sends its first window
            // without waiting for this end's settings, so the same cut works
            // for both.
            let mut buffer = vec![0; 64 * 1024];
            let mut taken = 0;
            while taken < 16 * 1024 {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => taken += n,
                }
            }
            drop(stream);
        });
        let client = client(address).await;
        let bytes = sample(64 * 1024 * 1024);
        let staged = Staged::new(&bytes);

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            upload(
                &uploads_over(1, h2),
                &client,
                &staged.original(bytes.len() as u64),
                false,
            ),
        )
        .await
        .expect("a reset ends the upload");
        let error = result.expect_err("a reset connection stored nothing");
        assert!(
            matches!(
                &error,
                GatewayError::Overloaded(message)
                    if message.starts_with("media upload request failed: ")
            ),
            "h2 {h2}: {error:?}"
        );
        staged.readers_stopped().await;
    }
}
