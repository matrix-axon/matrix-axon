//! `/send` against a stub server, old and new (#1212): the upload kind, the
//! advertised limit, and the `txn_id` a repeat of a failed send reuses.

use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::support::*;
use crate::api::AxonClient;
use crate::app::lifecycle::LifecycleOutcome;
use crate::app::{App, Mode, Status};

/// One request the stub answered.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: String,
    body: String,
}

/// What the stub server answers.
#[derive(Clone)]
struct Server {
    /// `GET /v1/capabilities`'s body, or `None` for a `404`, as from a server
    /// that predates the route.
    capabilities: Option<serde_json::Value>,
    /// Statuses `GET /v1/capabilities` answers first, in turn, before
    /// `capabilities` applies: a new server that couldn't answer.
    capabilities_failures: Arc<Mutex<Vec<u16>>>,
    /// `AccountDto.media_upload_limit`, omitted when `None`.
    upload_limit: Option<serde_json::Value>,
    /// The status `send-media` answers, in turn; `200` once they run out.
    send_media_statuses: Arc<Mutex<Vec<u16>>>,
    /// Written over a local file when capabilities are next asked for, as a
    /// file still being written changes during that round trip.
    rewrite_on_capabilities: Arc<Mutex<Option<(std::path::PathBuf, usize)>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    fn new(
        capabilities: Option<serde_json::Value>,
        upload_limit: Option<serde_json::Value>,
    ) -> Self {
        Self {
            capabilities,
            capabilities_failures: Arc::default(),
            upload_limit,
            send_media_statuses: Arc::default(),
            rewrite_on_capabilities: Arc::default(),
            seen: Arc::default(),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn requests_to(&self, fragment: &str) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|seen| seen.target.contains(fragment))
            .collect()
    }

    fn answer(&self, method: &str, target: &str) -> (u16, String) {
        let path = target.split('?').next().unwrap_or(target);
        if path == "/v1/capabilities" {
            if let Some((file, len)) = self.rewrite_on_capabilities.lock().unwrap().take() {
                std::fs::write(file, vec![1_u8; len]).unwrap();
            }
            let mut failures = self.capabilities_failures.lock().unwrap();
            if !failures.is_empty() {
                return (
                    failures.remove(0),
                    r#"{"error":{"code":"unavailable","message":"try again"}}"#.to_owned(),
                );
            }
            return match &self.capabilities {
                Some(body) => (200, serde_json::json!({ "data": body }).to_string()),
                None => (
                    404,
                    r#"{"error":{"code":"not_found","message":"no route"}}"#.to_owned(),
                ),
            };
        }
        if method == "GET" && path.starts_with("/v1/accounts/") {
            let mut account = serde_json::json!({
                "account_id": Uuid::nil(),
                "user_id": "@alice:example.com",
                "state": "active",
            });
            if let Some(limit) = &self.upload_limit {
                account["media_upload_limit"] = limit.clone();
            }
            return (200, serde_json::json!({ "data": account }).to_string());
        }
        if path.ends_with("/media/uploads") {
            let id = Uuid::from_u128(self.seen.lock().unwrap().len() as u128);
            return (
                200,
                serde_json::json!({ "data": { "upload_id": id } }).to_string(),
            );
        }
        if path.ends_with("/send-media") {
            let mut statuses = self.send_media_statuses.lock().unwrap();
            let status = if statuses.is_empty() {
                200
            } else {
                statuses.remove(0)
            };
            return if status == 200 {
                (200, r#"{"data":{"event_id":"$sent"}}"#.to_owned())
            } else {
                (
                    status,
                    r#"{"error":{"code":"timeout","message":"the homeserver did not answer"}}"#
                        .to_owned(),
                )
            };
        }
        (500, "unexpected request".to_owned())
    }

    async fn spawn(self) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let server = self.clone();
                tokio::spawn(async move { server.serve(socket).await });
            }
        });
        format!("http://{address}")
    }

    async fn serve(&self, mut socket: tokio::net::TcpStream) {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "connection closed before the headers ended");
            request.extend_from_slice(&buffer[..read]);
            if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
        };
        let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while request.len() < header_end + length {
            let read = socket.read(&mut buffer).await.unwrap();
            assert!(read > 0, "connection closed before the body ended");
            request.extend_from_slice(&buffer[..read]);
        }
        let mut words = head.split_whitespace();
        let method = words.next().unwrap_or_default().to_owned();
        let target = words.next().unwrap_or_default().to_owned();
        let body = String::from_utf8_lossy(&request[header_end..]).into_owned();
        let (status, reply) = self.answer(&method, &target);
        self.seen.lock().unwrap().push(Seen {
            method,
            target,
            headers: head,
            body,
        });
        let response = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    }
}

fn new_server() -> Server {
    Server::new(
        Some(serde_json::json!({
            "edit_url_previews": true,
            "media_upload_kinds": ["image", "file", "video", "audio"],
            "send_media_thumbnails": true,
        })),
        Some(serde_json::json!({ "max_bytes": 10 * 1024 * 1024, "homeserver_max_bytes": null })),
    )
}

/// A file of `len` bytes named `name` in a fresh directory.
fn local_file(name: &str, len: usize) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("axon-tui-send-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, vec![0_u8; len]).unwrap();
    path
}

fn app_for(base: String) -> (App, mpsc::UnboundedReceiver<LifecycleOutcome>) {
    let mut app = app_with_rooms(vec![room("!room:example.com", None, Some("Room"))]);
    app.rooms.selected = Some(0);
    app.mode = Mode::Compose;
    app.client = AxonClient::new(base, None);
    let (tx, rx) = mpsc::unbounded_channel();
    app.lifecycle_tx = Some(tx);
    (app, rx)
}

async fn send(
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<LifecycleOutcome>,
    path: &std::path::Path,
) -> String {
    app.send_media_to_room(path.to_string_lossy().into_owned(), Some("look".to_owned()));
    settle(app, rx).await
}

/// Type `line` and press Enter, as the user does.
async fn submit(
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<LifecycleOutcome>,
    line: &str,
) -> String {
    app.input.buffer = line.to_owned();
    app.move_cursor_to_end();
    let input = app.take_input_for_submit();
    app.handle_command(crate::command::parse(&input)).await;
    settle(app, rx).await
}

async fn settle(app: &mut App, rx: &mut mpsc::UnboundedReceiver<LifecycleOutcome>) -> String {
    let outcome = rx.recv().await.expect("the send reports back");
    app.handle_lifecycle_outcome(outcome).await;
    assert!(!app.media_send_busy);
    match &app.status {
        Status::Info(text) => text.clone(),
        Status::EventAction { redacted, .. } => (*redacted).to_owned(),
        other => format!("{other:?}"),
    }
}

fn json(seen: &Seen) -> serde_json::Value {
    serde_json::from_str(&seen.body).unwrap()
}

#[tokio::test]
async fn a_new_server_gets_video_and_audio_kinds_and_a_txn_id() {
    let server = new_server();
    let (mut app, mut rx) = app_for(server.clone().spawn().await);

    assert_eq!(
        send(&mut app, &mut rx, &local_file("clip.mp4", 64)).await,
        "sent"
    );
    assert_eq!(
        send(&mut app, &mut rx, &local_file("memo.m4a", 64)).await,
        "sent"
    );

    let uploads = server.requests_to("/media/uploads");
    assert_eq!(uploads.len(), 2);
    assert!(
        uploads[0].target.contains("kind=video"),
        "{}",
        uploads[0].target
    );
    assert!(uploads[0].headers.contains("video/mp4"));
    assert!(
        uploads[1].target.contains("kind=audio"),
        "{}",
        uploads[1].target
    );
    assert!(uploads[1].headers.contains("audio/mp4"));

    let sends = server.requests_to("/send-media");
    let ids: Vec<_> = sends
        .iter()
        .map(|seen| json(seen)["txn_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "two sends never share a txn_id");
    assert!(app.media_send_retries.is_empty());
}

#[tokio::test]
async fn an_older_server_gets_file_and_no_txn_id() {
    // The TUI upgraded before the server: no capabilities route, no limit.
    let server = Server::new(None, None);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);

    assert_eq!(
        send(&mut app, &mut rx, &local_file("clip.mp4", 64)).await,
        "sent"
    );

    let uploads = server.requests_to("/media/uploads");
    assert_eq!(uploads.len(), 1);
    assert!(
        uploads[0].target.contains("kind=file"),
        "{}",
        uploads[0].target
    );
    let sends = server.requests_to("/send-media");
    assert_eq!(sends.len(), 1);
    assert!(json(&sends[0]).get("txn_id").is_none());
}

#[tokio::test]
async fn a_server_with_the_route_but_not_the_kinds_gets_file() {
    let server = Server::new(Some(serde_json::json!({ "edit_url_previews": true })), None);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);

    assert_eq!(
        send(&mut app, &mut rx, &local_file("song.mp3", 64)).await,
        "sent"
    );

    let uploads = server.requests_to("/media/uploads");
    assert!(
        uploads[0].target.contains("kind=file"),
        "{}",
        uploads[0].target
    );
    assert!(json(&server.requests_to("/send-media")[0])
        .get("txn_id")
        .is_none());
}

#[tokio::test]
async fn a_new_server_that_cannot_answer_stops_the_send_and_enter_retries_it() {
    // Taking a failed capabilities read for an older server would send the
    // video as `m.file`, for good, with no `txn_id`.
    let server = new_server();
    server.capabilities_failures.lock().unwrap().push(503);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("clip.mp4", 64);
    let line = format!("/send {} look", path.display());

    let status = submit(&mut app, &mut rx, &line).await;

    assert_eq!(
        status,
        "send failed: clip.mp4 was not sent: the server's media features could not be \
         read (HTTP 503 Service Unavailable: unavailable: try again)"
    );
    assert!(server.requests_to("/media/uploads").is_empty());
    assert!(server.requests_to("/send-media").is_empty());
    assert_eq!(app.input.buffer, line, "the line comes back for Enter");
    assert!(app.media_send_retries.is_empty());

    let again = app.input.buffer.clone();
    assert_eq!(submit(&mut app, &mut rx, &again).await, "sent");
    let uploads = server.requests_to("/media/uploads");
    assert_eq!(uploads.len(), 1);
    assert!(
        uploads[0].target.contains("kind=video"),
        "{}",
        uploads[0].target
    );
    let sends = server.requests_to("/send-media");
    assert!(json(&sends[0])["txn_id"].is_string());
}

#[tokio::test]
async fn a_file_over_the_advertised_limit_is_refused_before_it_is_read() {
    let server = new_server();
    let (mut app, mut rx) = app_for(server.clone().spawn().await);

    let status = send(&mut app, &mut rx, &local_file("big.mp4", 11_000_000)).await;

    assert_eq!(
        status,
        "send failed: big.mp4 is 10.5 MiB, over this account's 10 MiB upload limit"
    );
    assert!(server.requests_to("/media/uploads").is_empty());
    assert!(server.requests_to("/send-media").is_empty());
}

#[tokio::test]
async fn the_same_send_after_a_timeout_reuses_its_txn_id() {
    let server = new_server();
    server.send_media_statuses.lock().unwrap().push(504);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("clip.mp4", 64);

    let status = send(&mut app, &mut rx, &path).await;
    assert!(
        status.contains("it may still arrive, and the same /send again will not post it twice"),
        "{status}"
    );
    assert!(!app.media_send_retries.is_empty());

    assert_eq!(send(&mut app, &mut rx, &path).await, "sent");
    let sends = server.requests_to("/send-media");
    assert_eq!(sends.len(), 2);
    assert_eq!(json(&sends[0])["txn_id"], json(&sends[1])["txn_id"]);
    assert!(
        app.media_send_retries.is_empty(),
        "a success forgets the id"
    );

    // A new send after that gets an id of its own.
    assert_eq!(send(&mut app, &mut rx, &path).await, "sent");
    let sends = server.requests_to("/send-media");
    assert_ne!(json(&sends[1])["txn_id"], json(&sends[2])["txn_id"]);
    assert!(server.seen().iter().all(|seen| seen.method != "DELETE"));
}

#[tokio::test]
async fn a_failed_send_comes_back_with_its_reply_and_enter_joins_it() {
    let server = new_server();
    server.send_media_statuses.lock().unwrap().push(504);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("my clip.mp4", 64);
    let typed = format!("/send '{}' look at this", path.display());
    app.pending_reply = Some("$parent".to_owned());

    let status = submit(&mut app, &mut rx, &typed).await;
    assert!(status.contains("may still arrive"), "{status}");
    let restored = app.input.buffer.clone();
    assert_eq!(
        restored,
        format!(
            "/send {} look at this",
            path.display().to_string().replace(' ', "\\ ")
        )
    );
    assert_eq!(app.pending_reply.as_deref(), Some("$parent"));

    // Enter on the restored line is the same send.
    assert_eq!(submit(&mut app, &mut rx, &restored).await, "sent");
    let sends = server.requests_to("/send-media");
    assert_eq!(sends.len(), 2);
    assert_eq!(json(&sends[0])["txn_id"], json(&sends[1])["txn_id"]);
    assert_eq!(json(&sends[1])["reply_to"], "$parent");
    assert_eq!(json(&sends[1])["caption"], "look at this");
    assert!(app.input.buffer.is_empty(), "a success restores nothing");
    assert_eq!(app.pending_reply, None);
}

#[tokio::test]
async fn a_local_refusal_comes_back_with_its_thread_target() {
    let server = new_server();
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("big.mp4", 11_000_000);
    app.pending_thread = Some("$root".to_owned());

    let status = submit(&mut app, &mut rx, &format!("/send {}", path.display())).await;

    assert!(status.contains("upload limit"), "{status}");
    assert_eq!(app.input.buffer, format!("/send {}", path.display()));
    assert_eq!(app.pending_thread.as_deref(), Some("$root"));
    assert!(server.requests_to("/send-media").is_empty());
}

#[tokio::test]
async fn a_failed_send_never_replaces_what_the_user_did_meanwhile() {
    let server = new_server();
    server
        .send_media_statuses
        .lock()
        .unwrap()
        .extend([504, 504, 504]);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("clip.mp4", 64);
    let line = format!("/send {}", path.display());

    // Text typed during the flight stays, and the reply is not revived.
    app.pending_reply = Some("$parent".to_owned());
    app.input.buffer = line.clone();
    let input = app.take_input_for_submit();
    app.handle_command(crate::command::parse(&input)).await;
    app.input.buffer = "hello".to_owned();
    settle(&mut app, &mut rx).await;
    assert_eq!(app.input.buffer, "hello");
    assert_eq!(app.pending_reply, None);

    // A new reply target set during the flight stays as it is.
    app.input.buffer.clear();
    app.pending_reply = Some("$parent".to_owned());
    app.input.buffer = line.clone();
    let input = app.take_input_for_submit();
    app.handle_command(crate::command::parse(&input)).await;
    app.pending_reply = Some("$newer".to_owned());
    settle(&mut app, &mut rx).await;
    assert!(app.input.buffer.is_empty());
    assert_eq!(app.pending_reply.as_deref(), Some("$newer"));

    // Nothing comes back into another room.
    app.pending_reply = None;
    app.rooms
        .rooms
        .push(room("!other:example.com", None, Some("Other")));
    app.input.buffer = line;
    let input = app.take_input_for_submit();
    app.handle_command(crate::command::parse(&input)).await;
    app.rooms.selected = Some(1);
    settle(&mut app, &mut rx).await;
    assert!(app.input.buffer.is_empty());
}

#[tokio::test]
async fn another_send_in_between_keeps_a_failed_sends_txn_id() {
    let server = new_server();
    server
        .send_media_statuses
        .lock()
        .unwrap()
        .extend([504, 200]);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let first = local_file("clip.mp4", 64);
    let other = local_file("song.mp3", 64);

    assert!(send(&mut app, &mut rx, &first)
        .await
        .contains("may still arrive"));
    assert_eq!(send(&mut app, &mut rx, &other).await, "sent");
    assert_eq!(send(&mut app, &mut rx, &first).await, "sent");

    let ids: Vec<_> = server
        .requests_to("/send-media")
        .iter()
        .map(|seen| json(seen)["txn_id"].clone())
        .collect();
    assert_eq!(ids[0], ids[2], "the retry joins the first send");
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn a_file_that_changes_before_it_is_read_is_remembered_as_read() {
    let server = new_server();
    server.send_media_statuses.lock().unwrap().push(504);
    let (mut app, mut rx) = app_for(server.clone().spawn().await);
    let path = local_file("export.mp4", 64);
    // The file grows after /send's first look at it and before it is read.
    *server.rewrite_on_capabilities.lock().unwrap() = Some((path.clone(), 128));

    assert!(send(&mut app, &mut rx, &path)
        .await
        .contains("may still arrive"));
    assert_eq!(send(&mut app, &mut rx, &path).await, "sent");

    let uploads = server.requests_to("/media/uploads");
    assert_eq!(
        uploads[0].body.len(),
        128,
        "the bytes read are the bytes sent"
    );
    let sends = server.requests_to("/send-media");
    assert_eq!(json(&sends[0])["txn_id"], json(&sends[1])["txn_id"]);
}
