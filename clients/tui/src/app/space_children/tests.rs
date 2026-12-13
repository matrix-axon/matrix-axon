use super::*;
use crate::api::{LiveFrame, RoomDetailsChangedDto};
use crate::command::Command;
use crate::config::TuiConfig;
use crossterm::event::{KeyEvent, KeyModifiers};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SPACE: &str = "!space:srv";
/// A fixed wall clock for staleness labels.
const NOW_MS: i64 = 1_800_000_000_000;

fn account() -> Uuid {
    Uuid::from_u128(7)
}

fn room(id: &str, name: &str, room_type: Option<&str>) -> RoomDto {
    RoomDto {
        account_id: account(),
        account_user_id: Some("@me:srv".to_owned()),
        room_id: id.to_owned(),
        name: Some(name.to_owned()),
        topic: None,
        avatar_url: None,
        display_name: None,
        canonical_alias: Some(format!("#{}:srv", name.to_lowercase().replace(' ', "-"))),
        room_type: room_type.map(str::to_owned),
        last_activity_ts: 0,
        last_event_id: None,
        notification_count: 0,
        highlight_count: 0,
        tags: Vec::new(),
        is_direct: false,
    }
}

fn space_key() -> RoomKey {
    RoomKey {
        account_id: account(),
        room_id: SPACE.to_owned(),
    }
}

/// A space and one joined child. A closed port makes any unplanned request
/// fail fast instead of reaching a developer's Axon.
fn app_with(client: AxonClient) -> App {
    let mut app = App::new(
        client,
        None,
        TuiConfig::test_default(),
        ratatui_image::picker::Picker::halfblocks(),
    );
    app.rooms.rooms = vec![
        room(SPACE, "Watershed", Some("m.space")),
        room("!river:srv", "River Talk", None),
    ];
    app.rooms.selected = Some(1);
    app.spaces.focus = Some(space_key());
    app
}

fn app() -> App {
    app_with(AxonClient::new("http://127.0.0.1:1".to_owned(), None))
}

/// The app with an outcome channel, so reads start.
fn wired(mut app: App) -> (App, mpsc::UnboundedReceiver<SpaceChildrenOutcome>) {
    let (tx, rx) = mpsc::unbounded_channel();
    app.space_children.tx = Some(tx);
    (app, rx)
}

fn discovered(name: &str) -> Value {
    json!({
        "status": "available", "source": "hierarchy",
        "observed_at": NOW_MS - 60_000, "expires_at": NOW_MS + 3_600_000,
        "withheld": [], "name": name, "topic": "Counting fish", "avatar_url": null,
        "canonical_alias": null, "num_joined_members": 12, "join_rule": "public",
        "room_type": null, "world_readable": true, "guest_can_join": false,
        "encryption": null, "room_version": "11"
    })
}

fn child(id: &str, joined: bool, found: Value) -> Value {
    json!({
        "room_id": id, "parent_room_id": SPACE, "via": ["srv"], "order": null,
        "suggested": false, "name": null, "avatar_url": null, "room_type": null,
        "joined": joined, "discovered": found
    })
}

fn crawl(state: &str, outcome: Value) -> Value {
    json!({
        "state": state, "outcome": outcome, "pages": 1, "page_limit": 50,
        "rooms_cached": 1, "started_at": NOW_MS - 1000, "completed_at": null,
        "expires_at": null, "support": "supported", "failure": null,
        "next_attempt_at": null
    })
}

fn page(children: Vec<Value>, cursor: Option<&str>, total: u64) -> Value {
    json!({
        "room_id": SPACE, "children": children, "next_cursor": cursor,
        "total_children": total, "discovery": crawl("running", json!("in_progress"))
    })
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("fixture decodes")
}

fn list(children: Vec<Value>, cursor: Option<&str>, total: u64) -> ChildList {
    let page: SpaceChildrenPage = decode(page(children, cursor, total));
    ChildList {
        rows: page.children,
        next_cursor: page.next_cursor,
        total: page.total_children,
        crawl: page.discovery,
        followed: HashSet::new(),
    }
}

fn three_children() -> Vec<Value> {
    vec![
        child("!river:srv", true, Value::Null),
        child("!salmon:srv", false, discovered("Salmon Count")),
        child("!quiet:srv", false, Value::Null),
    ]
}

fn text(app: &App) -> Vec<String> {
    app.space_children_lines_at(200, NOW_MS)
        .0
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect()
}

fn line<'a>(lines: &'a [String], prefix: &str) -> &'a str {
    lines
        .iter()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?} in {lines:#?}"))
}

fn state(app: &App) -> &SpaceChildrenState {
    app.space_children.state.as_ref().expect("popup state")
}

fn list_request(app: &App) -> u64 {
    state(app).read.request.expect("a list read in flight")
}

fn settle_list(app: &mut App, result: Result<ChildList, ReadError>, now: Instant) {
    let generation = list_request(app);
    app.apply_space_children_outcome_at(
        SpaceChildrenOutcome::List {
            key: space_key(),
            generation,
            kind: ListReadKind::Walk,
            result,
        },
        now,
        NOW_MS,
    );
}

fn settle_preview(app: &mut App, result: Result<RoomDiscoveryDto, ReadError>, now: Instant) {
    let preview = state(app).preview.as_ref().expect("preview");
    let generation = preview.read.request.expect("a preview read in flight");
    let room_id = preview.room_id.clone();
    app.apply_space_children_outcome_at(
        SpaceChildrenOutcome::Preview {
            key: space_key(),
            room_id,
            generation,
            result,
        },
        now,
        NOW_MS,
    );
}

fn failed() -> ReadError {
    ReadError::invalid("connection refused")
}

fn frame(account_id: Uuid, room_id: &str, sources: Vec<RoomDetailSource>) -> LiveFrame {
    LiveFrame::RoomDetails {
        account_id,
        payload: RoomDetailsChangedDto {
            room_id: room_id.to_owned(),
            sources,
        },
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// An opened popup whose first walk loaded the three standard children.
fn loaded() -> (App, mpsc::UnboundedReceiver<SpaceChildrenOutcome>, Instant) {
    let (mut app, rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    settle_list(&mut app, Ok(list(three_children(), None, 3)), now);
    (app, rx, now)
}

struct Reply {
    status: &'static str,
    body: String,
}

impl Reply {
    fn ok(data: Value) -> Self {
        Self {
            status: "200 OK",
            body: json!({ "data": data }).to_string(),
        }
    }
}

/// Answer requests in order and report each request's head and body.
struct Stub {
    client: AxonClient,
    requests: mpsc::UnboundedReceiver<String>,
    abort: AbortHandle,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl Stub {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let (tx, requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buffer[..n]);
                    let text = String::from_utf8_lossy(&request);
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break;
                    }
                }
                tx.send(String::from_utf8(request).unwrap()).unwrap();
                let response = format!(
                    "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body,
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        Self {
            client,
            requests,
            abort: task.abort_handle(),
        }
    }

    async fn request(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .unwrap()
            .expect("a request")
    }
}

fn target(request: &str) -> &str {
    request.split_whitespace().nth(1).unwrap()
}

async fn next_outcome(
    rx: &mut mpsc::UnboundedReceiver<SpaceChildrenOutcome>,
) -> SpaceChildrenOutcome {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .expect("an outcome")
}

fn hierarchy_path() -> String {
    format!(
        "/v1/accounts/{}/rooms/%21space%3Asrv/space/hierarchy",
        account()
    )
}

#[tokio::test]
async fn children_reads_one_enriched_page_and_labels_each_child() {
    let mut stub = Stub::new(vec![Reply::ok(page(three_children(), None, 3))]).await;
    let (mut app, mut rx) = wired(app_with(stub.client.clone()));

    app.handle_command(Command::Space(None)).await;

    assert_eq!(app.mode, Mode::Popup(PopupKind::SpaceChildren));
    let request = stub.request().await;
    assert_eq!(
        target(&request),
        format!("{}?limit=50&enrich=true", hierarchy_path())
    );
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);

    let lines = text(&app);
    assert_eq!(line(&lines, "Space:"), "Space: Watershed");
    assert_eq!(line(&lines, "Children:"), "Children: 3");
    assert_eq!(
        line(&lines, "Space directory:"),
        "Space directory: reading (1 room so far, 1 page read)"
    );
    // A joined child is titled from the room list, never from discovery.
    let river = lines.iter().position(|l| l == "> River Talk").unwrap();
    assert_eq!(lines[river + 1], "    joined");
    let salmon = lines.iter().position(|l| l == "  Salmon Count").unwrap();
    assert!(
        lines[salmon + 1].starts_with(
            "    not joined · anyone can join · 12 members · from the space directory, updated "
        ),
        "{}",
        lines[salmon + 1]
    );
    // Not yet in the directory while a crawl runs, never a guess.
    let quiet = lines.iter().position(|l| l == "  !quiet:srv").unwrap();
    assert_eq!(
        lines[quiet + 1],
        "    not joined · reading the space directory…"
    );
}

#[tokio::test]
async fn the_last_row_loads_the_next_page_without_enrichment() {
    let ids = |range: std::ops::Range<usize>| -> Vec<Value> {
        range
            .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
            .collect()
    };
    let mut stub = Stub::new(vec![
        Reply::ok(page(ids(0..50), Some("c1"), 52)),
        // A link that moved between pages is shown once.
        Reply::ok(page(ids(49..52), None, 52)),
    ])
    .await;
    let (mut app, mut rx) = wired(app_with(stub.client.clone()));
    app.open_space_children(space_key());
    stub.request().await;
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    assert_eq!(
        line(&text(&app), "Children:"),
        "Children: showing 50 of 52 (more load at the end of the list)"
    );

    // Paging toward the end reads nothing until the last loaded row.
    for _ in 0..6 {
        app.handle_key(key(KeyCode::PageDown)).await;
    }
    assert!(state(&app).read.request.is_none());
    app.handle_key(key(KeyCode::PageDown)).await;

    assert_eq!(
        line(&text(&app), "Children:"),
        "Children: showing 50 of 52 (loading more…)"
    );
    let request = stub.request().await;
    assert_eq!(
        target(&request),
        format!("{}?limit=50&enrich=false&cursor=c1", hierarchy_path())
    );
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    let rows = state(&app).rows();
    assert_eq!(rows.len(), 52);
    assert_eq!(rows[51].room_id, "!r51:srv");
    assert_eq!(line(&text(&app), "Children:"), "Children: 52");
    assert_eq!(state(&app).selected.as_deref(), Some("!r49:srv"));
}

#[tokio::test]
async fn a_cursor_that_pages_back_to_an_earlier_page_ends_paging() {
    let ids = |range: std::ops::Range<usize>| -> Vec<Value> {
        range
            .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
            .collect()
    };
    let mut stub = Stub::new(vec![
        Reply::ok(page(ids(0..50), Some("c1"), 120)),
        Reply::ok(page(ids(50..100), Some("c2"), 120)),
        // Not the cursor just sent, but one the list already followed.
        Reply::ok(page(ids(0..10), Some("c1"), 120)),
    ])
    .await;
    let (mut app, mut rx) = wired(app_with(stub.client.clone()));
    app.open_space_children(space_key());
    stub.request().await;
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);

    for cursor in ["c1", "c2"] {
        for _ in 0..20 {
            if state(&app).read.request.is_some() {
                break;
            }
            app.handle_key(key(KeyCode::PageDown)).await;
        }
        let request = stub.request().await;
        assert!(target(&request).ends_with(&format!("cursor={cursor}")));
        let outcome = next_outcome(&mut rx).await;
        app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    }

    assert_eq!(state(&app).rows().len(), 100);
    assert!(!state(&app).can_load_more());
    assert!(!state(&app).more_wanted);
    let lines = text(&app);
    assert_eq!(line(&lines, "Children:"), "Children: showing 100 of 120");
    assert_eq!(
        line(&lines, "Refresh:"),
        "Refresh: unavailable (request failed: space hierarchy repeated a cursor); showing the last answer"
    );
    // Down at the end no longer asks for the circle again.
    app.handle_key(key(KeyCode::Down)).await;
    assert!(state(&app).read.request.is_none());
}

#[tokio::test]
async fn a_hierarchy_frame_rewalks_the_loaded_rows_and_keeps_the_selection() {
    let first = vec![
        child("!river:srv", true, Value::Null),
        child("!salmon:srv", false, Value::Null),
    ];
    let renamed = vec![
        child("!river:srv", true, Value::Null),
        child("!salmon:srv", false, discovered("Salmon Count")),
    ];
    let mut stub = Stub::new(vec![
        Reply::ok(page(first, None, 2)),
        Reply::ok(page(renamed, None, 2)),
    ])
    .await;
    let (mut app, mut rx) = wired(app_with(stub.client.clone()));
    app.open_space_children(space_key());
    stub.request().await;
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    app.handle_key(key(KeyCode::Down)).await;

    // Another account's frame for the same room ID, and another space's,
    // change nothing.
    app.handle_live_frame(frame(
        Uuid::from_u128(8),
        SPACE,
        vec![RoomDetailSource::SpaceHierarchy],
    ));
    app.handle_live_frame(frame(
        account(),
        "!other:srv",
        vec![RoomDetailSource::SpaceHierarchy],
    ));
    assert!(state(&app).read.request.is_none());

    app.handle_live_frame(frame(
        account(),
        SPACE,
        vec![RoomDetailSource::SpaceHierarchy],
    ));
    let request = stub.request().await;
    assert_eq!(
        target(&request),
        format!("{}?limit=50&enrich=true", hierarchy_path())
    );
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    assert!(text(&app).contains(&"> Salmon Count".to_owned()));
}

#[tokio::test]
async fn a_walk_covers_the_loaded_count_before_replacing_the_list() {
    // 60 rows were loaded: a re-walk reads pages until it has 60 again.
    let mut stub = Stub::new(vec![
        Reply::ok(page(
            (0..50)
                .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
                .collect(),
            Some("c1"),
            80,
        )),
        Reply::ok(page(
            (50..70)
                .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
                .collect(),
            Some("c3"),
            80,
        )),
    ])
    .await;
    let found = walk_children(&stub.client, &space_key(), 60).await.unwrap();
    assert!(target(&stub.request().await).ends_with("enrich=true"));
    assert!(target(&stub.request().await).ends_with("enrich=false&cursor=c1"));
    assert_eq!(found.rows.len(), 70);
    assert_eq!(found.next_cursor.as_deref(), Some("c3"));
}

#[tokio::test]
async fn a_walk_that_runs_out_of_pages_fails_instead_of_truncating() {
    // Short pages: 40 of them still cover only 40 of the 60 loaded rows.
    let replies = (0..WALK_MAX_PAGES)
        .map(|n| {
            Reply::ok(page(
                vec![child(&format!("!r{n}:srv"), false, Value::Null)],
                Some(&format!("c{n}")),
                80,
            ))
        })
        .collect();
    let stub = Stub::new(replies).await;
    let error = walk_children(&stub.client, &space_key(), 60)
        .await
        .unwrap_err();
    assert_eq!(error.message, "space hierarchy read reached its page limit");

    // The popup keeps the list it had and backs off.
    let (mut app, _rx, now) = loaded();
    app.refresh_space_children(now);
    settle_list(&mut app, Err(error), now);
    assert_eq!(state(&app).rows().len(), 3);
    assert!(state(&app).read.retry_at.is_some());
}

#[tokio::test]
async fn malformed_pages_fail_without_replacing_the_list() {
    for (body, message) in [
        (
            json!({"room_id": "!elsewhere:srv", "children": [], "next_cursor": null,
                   "total_children": 0}),
            "invalid space hierarchy page",
        ),
        (
            page(vec![child("not-a-room", false, Value::Null)], None, 1),
            "invalid space hierarchy child",
        ),
        (
            page(
                vec![child("!a:srv", false, Value::Null)],
                Some("has space"),
                2,
            ),
            "invalid space hierarchy cursor",
        ),
    ] {
        let stub = Stub::new(vec![Reply::ok(body)]).await;
        let error = walk_children(&stub.client, &space_key(), 50)
            .await
            .unwrap_err();
        assert_eq!(error.message, message);
    }
    let stub = Stub::new(vec![
        Reply::ok(page(
            vec![child("!a:srv", false, Value::Null)],
            Some("c1"),
            3,
        )),
        Reply::ok(page(
            vec![child("!b:srv", false, Value::Null)],
            Some("c1"),
            3,
        )),
    ])
    .await;
    let error = walk_children(&stub.client, &space_key(), 50)
        .await
        .unwrap_err();
    assert_eq!(error.message, "space hierarchy repeated a cursor");

    let (mut app, _rx, now) = loaded();
    app.refresh_space_children(now);
    settle_list(
        &mut app,
        Err(ReadError::invalid("invalid space hierarchy page")),
        now,
    );
    let lines = text(&app);
    assert_eq!(line(&lines, "Children:"), "Children: 3");
    assert_eq!(
        line(&lines, "Refresh:"),
        "Refresh: unavailable (request failed: invalid space hierarchy page); showing the last answer (retrying)"
    );
}

#[tokio::test]
async fn failures_back_off_and_only_reconnect_or_refresh_skip_the_wait() {
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    settle_list(&mut app, Err(failed()), now);
    assert!(state(&app).read.request.is_none());

    // A notification waits out the backoff.
    app.note_space_children_details_changed_at(
        &space_key(),
        &[RoomDetailSource::SpaceHierarchy],
        now,
        NOW_MS,
    );
    app.poll_space_children(now + Duration::from_secs(29));
    assert!(state(&app).read.request.is_none());
    app.poll_space_children(now + Duration::from_secs(30));
    settle_list(&mut app, Err(failed()), now + Duration::from_secs(30));
    assert_eq!(
        state(&app).read.retry_at,
        Some(now + Duration::from_secs(90))
    );

    // One reconnect skips the window; a second one in the same streak waits.
    app.note_space_children_reconnect(now + Duration::from_secs(31));
    settle_list(&mut app, Err(failed()), now + Duration::from_secs(31));
    app.note_space_children_reconnect(now + Duration::from_secs(32));
    assert!(state(&app).read.request.is_none());

    // Explicit refresh retries at once and starts the ladder over.
    app.refresh_space_children(now + Duration::from_secs(33));
    settle_list(&mut app, Err(failed()), now + Duration::from_secs(33));
    assert_eq!(
        state(&app).read.retry_at,
        Some(now + Duration::from_secs(63))
    );
}

#[tokio::test]
async fn an_older_axon_without_the_route_is_not_retried() {
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    settle_list(
        &mut app,
        Err(ReadError {
            message: "404".to_owned(),
            unsupported: true,
            repeated_cursor: false,
        }),
        now,
    );
    app.poll_space_children(now + Duration::from_secs(600));
    assert!(state(&app).read.request.is_none());
    assert_eq!(
        line(&text(&app), "Children:"),
        "Children: unavailable (this axon server does not provide it)"
    );
}

#[tokio::test]
async fn a_preview_reads_discovery_and_never_guesses_encryption() {
    let (mut app, _rx, now) = loaded();
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;

    assert_eq!(app.mode, Mode::Popup(PopupKind::SpaceChildren));
    let preview = state(&app).preview.as_ref().expect("preview");
    assert_eq!(preview.room_id, "!salmon:srv");
    assert!(preview.read.request.is_some());
    // The list row's copy stands in until /discovery answers.
    let lines = text(&app);
    assert_eq!(line(&lines, "Name:"), "Name: Salmon Count");
    assert_eq!(
        line(&lines, "Encryption:"),
        "Encryption: unknown (your homeserver did not report it)"
    );
    assert_eq!(line(&lines, "Summary:"), "Summary: loading…");
    assert_eq!(line(&lines, "Join:"), "Join: through srv");

    let mut answer = discovered("Salmon Count");
    answer["source"] = json!("summary");
    answer["encryption"] = json!("m.megolm.v1.aes-sha2");
    answer["withheld"] = json!(["topic"]);
    answer["topic"] = Value::Null;
    settle_preview(
        &mut app,
        Ok(decode(json!({
            "room_id": "!salmon:srv", "eligible": true, "discovered": answer,
            "support": "supported", "refresh": { "state": "idle" }
        }))),
        now,
    );
    let lines = text(&app);
    assert_eq!(
        line(&lines, "Encryption:"),
        "Encryption: m.megolm.v1.aes-sha2"
    );
    assert_eq!(line(&lines, "Topic:"), "Topic: unknown (not reported)");
    assert_eq!(line(&lines, "Withheld:"), "Withheld: topic (malformed)");
    assert!(line(&lines, "Source:").starts_with("Source: from the room summary, updated "));
    assert_eq!(line(&lines, "Summary:"), "Summary: current");

    // Esc returns to the list; a second Esc closes.
    app.handle_key(key(KeyCode::Esc)).await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::SpaceChildren));
    assert!(state(&app).preview.is_none());
    app.handle_key(key(KeyCode::Esc)).await;
    assert_eq!(app.mode, Mode::Compose);
}

#[tokio::test]
async fn preview_frames_follow_the_room_and_the_fallback_crawl() {
    let (mut app, _rx, now) = loaded();
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    let unanswered = decode(json!({
        "room_id": "!salmon:srv", "eligible": true, "discovered": null,
        "support": "unsupported", "refresh": { "state": "idle" }
    }));
    settle_preview(&mut app, Ok(unanswered), now);
    assert_eq!(
        line(&text(&app), "Summary:"),
        "Summary: room summaries are not supported by your homeserver; the space directory fills this in"
    );

    // Without room summaries, a crawl of any linking space may answer.
    app.note_space_children_details_changed_at(
        &RoomKey {
            account_id: account(),
            room_id: "!another-space:srv".to_owned(),
        },
        &[RoomDetailSource::SpaceHierarchy],
        now,
        NOW_MS,
    );
    let answer = decode(json!({
        "room_id": "!salmon:srv", "eligible": true,
        "discovered": discovered("Salmon Count"),
        "support": "unsupported", "refresh": { "state": "idle" }
    }));
    settle_preview(&mut app, Ok(answer), now);

    // A current answer stops those re-reads; the room's own frame still reads.
    app.note_space_children_details_changed_at(
        &RoomKey {
            account_id: account(),
            room_id: "!another-space:srv".to_owned(),
        },
        &[RoomDetailSource::SpaceHierarchy],
        now,
        NOW_MS,
    );
    let preview = state(&app).preview.as_ref().unwrap();
    assert!(preview.read.request.is_none());
    app.note_space_children_details_changed_at(
        &RoomKey {
            account_id: account(),
            room_id: "!salmon:srv".to_owned(),
        },
        &[RoomDetailSource::Discovery],
        now,
        NOW_MS,
    );
    assert!(state(&app).preview.as_ref().unwrap().read.request.is_some());
}

#[tokio::test]
async fn joining_from_a_preview_uses_the_spaces_account_and_link_servers() {
    let mut stub = Stub::new(vec![Reply::ok(json!({ "room_id": "!salmon:srv" }))]).await;
    // Popup reads go to the closed port; only the join reaches the stub.
    let (mut app, _rx) = wired(app());
    let (action_tx, mut action_rx) = mpsc::unbounded_channel();
    app.set_room_action_sender(action_tx);
    let now = Instant::now();
    app.open_space_children(space_key());
    let mut salmon = child("!salmon:srv", false, discovered("Salmon Count"));
    salmon["via"] = json!([
        "a.example",
        "not a server",
        "b.example",
        "a.example",
        "c.example",
        "d.example"
    ]);
    settle_list(
        &mut app,
        Ok(list(
            vec![child("!river:srv", true, Value::Null), salmon],
            None,
            2,
        )),
        now,
    );
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        line(&text(&app), "Join:"),
        "Join: through a.example, b.example, c.example"
    );

    app.client = stub.client.clone();
    app.handle_key(key(KeyCode::Enter)).await;

    assert_eq!(app.mode, Mode::Compose);
    assert!(app.space_children.state.as_ref().unwrap().preview.is_none());
    let request = stub.request().await;
    assert_eq!(
        target(&request),
        format!("/v1/accounts/{}/rooms/join", account())
    );
    let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        body,
        json!({
            "room_id_or_alias": "!salmon:srv",
            "server_names": ["a.example", "b.example", "c.example"]
        })
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), action_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.action.room_title, "Salmon Count");
    assert_eq!(
        outcome.action.join_source,
        "https://matrix.to/#/!salmon:srv?via=a.example&via=b.example&via=c.example"
    );
}

#[tokio::test]
async fn enter_on_a_joined_child_opens_it_and_closes_the_popup() {
    let (mut app, _rx, _) = loaded();
    app.rooms.selected = Some(0);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert_eq!(app.rooms.selected, Some(1));
    assert!(state(&app).read.request.is_none());
}

#[tokio::test]
async fn synced_state_replaces_discovered_fields_for_a_joined_child() {
    let (mut app, _rx) = wired(app());
    app.open_space_children(space_key());
    // A row that still carries a discovered name, for a room the room list
    // now contains: the join has landed, and synced state wins.
    settle_list(
        &mut app,
        Ok(list(
            vec![child("!river:srv", false, discovered("Old Name"))],
            None,
            1,
        )),
        Instant::now(),
    );
    let lines = text(&app);
    assert_eq!(lines[lines.len() - 2], "> River Talk");
    assert_eq!(lines[lines.len() - 1], "    joined");
}

#[tokio::test]
async fn a_failed_crawl_is_resumed_once_its_backoff_ends() {
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    let mut found = list(three_children(), None, 3);
    found.crawl = decode(json!({
        "state": "idle", "outcome": "failed", "pages": 2, "rooms_cached": 30,
        "support": "supported", "failure": "timeout",
        "next_attempt_at": NOW_MS + 60_000
    }));
    settle_list(&mut app, Ok(found), now);
    let lines = text(&app);
    assert!(
        line(&lines, "Space directory:").starts_with(
            "Space directory: unavailable (failed: timed out; 30 rooms so far) (retry no earlier than "
        ),
        "{lines:#?}"
    );
    app.poll_space_children(now + Duration::from_secs(59));
    assert!(state(&app).read.request.is_none());
    app.poll_space_children(now + Duration::from_secs(60));
    assert!(state(&app).read.request.is_some());
}

#[tokio::test]
async fn loading_more_stops_at_the_cap_even_mid_page() {
    let ids = |range: std::ops::Range<usize>| -> Vec<Value> {
        range
            .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
            .collect()
    };
    let mut stub = Stub::new(vec![Reply::ok(page(ids(990..1040), Some("c2"), 2000))]).await;
    // The opening walk goes to the closed port; only the page reaches the stub.
    let (mut app, mut rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    // Short or deduplicated pages can leave a list just under the cap.
    settle_list(&mut app, Ok(list(ids(0..990), Some("c1"), 2000)), now);
    app.client = stub.client.clone();
    for _ in 0..200 {
        if state(&app).read.request.is_some() {
            break;
        }
        app.handle_key(key(KeyCode::PageDown)).await;
    }
    stub.request().await;
    // The failed opening walk's late answer is dropped on the way.
    while state(&app).read.request.is_some() {
        let outcome = next_outcome(&mut rx).await;
        app.apply_space_children_outcome_at(outcome, now, NOW_MS);
    }

    assert_eq!(state(&app).rows().len(), MAX_LOADED_CHILDREN);
    assert!(!state(&app).can_load_more());
    assert!(line(&text(&app), "Children:").ends_with("(this list loads at most 1000)"));
}

#[tokio::test]
async fn a_crawl_that_stays_due_backs_off_instead_of_rewalking_every_five_seconds() {
    // Axon leaves a crawl idle when it will not start it, for example when
    // every child is joined; the past `next_attempt_at` comes back unchanged.
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    let stuck = |at: i64| -> ChildList {
        let mut found = list(three_children(), None, 3);
        found.crawl = decode(json!({
            "state": "idle", "outcome": "failed", "pages": 2, "rooms_cached": 30,
            "support": "supported", "failure": "timeout", "next_attempt_at": at
        }));
        found
    };
    settle_list(&mut app, Ok(stuck(NOW_MS - 1_000)), now);

    // The first deadline is the usual five-second floor.
    app.poll_space_children(now + Duration::from_secs(5));
    assert!(state(&app).read.request.is_some());
    // Each unchanged answer waits 30 s, then 60 s, then longer.
    let mut at = now + Duration::from_secs(5);
    for wait in [30, 60, 120, 240, 240] {
        settle_list(&mut app, Ok(stuck(NOW_MS - 1_000)), at);
        app.poll_space_children(at + Duration::from_secs(wait - 1));
        assert!(
            state(&app).read.request.is_none(),
            "re-read before {wait} s"
        );
        at += Duration::from_secs(wait);
        app.poll_space_children(at);
        assert!(state(&app).read.request.is_some(), "no re-read at {wait} s");
    }

    // A new backoff from the server starts over at its own time.
    settle_list(&mut app, Ok(stuck(NOW_MS + 10_000)), at);
    app.poll_space_children(at + Duration::from_secs(10));
    assert!(state(&app).read.request.is_some());
}

#[tokio::test]
async fn up_on_a_one_row_list_does_not_load_more() {
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    settle_list(
        &mut app,
        Ok(list(
            vec![child("!river:srv", true, Value::Null)],
            Some("c1"),
            60,
        )),
        now,
    );
    app.handle_key(key(KeyCode::Up)).await;
    assert!(state(&app).read.request.is_none());
    assert!(!state(&app).more_wanted);
    app.handle_key(key(KeyCode::Down)).await;
    assert!(state(&app).read.request.is_some());
}

#[tokio::test]
async fn closing_cancels_reads_and_drops_late_answers() {
    let (mut app, _rx) = wired(app());
    app.open_space_children(space_key());
    let generation = list_request(&app);
    app.handle_key(key(KeyCode::Esc)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(state(&app).read.request.is_none());
    app.apply_space_children_outcome_at(
        SpaceChildrenOutcome::List {
            key: space_key(),
            generation,
            kind: ListReadKind::Walk,
            result: Ok(list(three_children(), None, 3)),
        },
        Instant::now(),
        NOW_MS,
    );
    assert!(state(&app).list.is_none());
    // Frames for a closed popup start nothing.
    app.note_space_children_details_changed_at(
        &space_key(),
        &[RoomDetailSource::SpaceHierarchy],
        Instant::now(),
        NOW_MS,
    );
    assert!(state(&app).read.request.is_none());
}

#[tokio::test]
async fn space_targets_resolve_by_name_alias_or_prefix_and_report_ambiguity() {
    let mut app = app();
    app.rooms
        .rooms
        .push(room("!front:srv", "Waterfront", Some("m.space")));
    assert_eq!(
        app.resolve_space_target("#watershed:srv").unwrap().room_id,
        SPACE
    );
    assert_eq!(
        app.resolve_space_target("watershed").unwrap().room_id,
        SPACE
    );
    assert_eq!(
        app.resolve_space_target("waterf").unwrap().room_id,
        "!front:srv"
    );
    assert_eq!(
        app.resolve_space_target("water").unwrap_err(),
        "space name is ambiguous: Watershed, Waterfront"
    );
    // Rooms are not spaces.
    assert_eq!(
        app.resolve_space_target("River Talk").unwrap_err(),
        "space not found: River Talk"
    );
    assert_eq!(
        app.space_completion_candidates("wat"),
        ["Waterfront", "Watershed"]
    );

    app.spaces.focus = None;
    app.handle_command(Command::Space(None)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert_eq!(
        app.status.text(false),
        "focus a space or name one before using /space"
    );
}

#[test]
fn server_text_cannot_reorder_or_break_a_row() {
    let mut app = app();
    let mut found = discovered("Evil\u{202E}Name\nX");
    found["canonical_alias"] = json!("#a:srv");
    let mut state = SpaceChildrenState::new(space_key());
    state.list = Some(list(vec![child("!x:srv", false, found)], None, 1));
    app.space_children.state = Some(state);
    assert!(text(&app).contains(&"> EvilName X".to_owned()));
}

#[test]
fn crawl_lines_name_each_outcome_and_staleness() {
    let crawl = |value: Value| -> SpaceDiscoveryDto { decode(value) };
    let at = |value: Value| crawl_line(&crawl(value), TimeFormat::H24, NOW_MS);
    assert_eq!(at(json!({})), "not read yet");
    assert_eq!(at(json!({"state": "queued"})), "queued");
    assert_eq!(
        at(json!({"support": "unsupported", "outcome": "failed"})),
        "unavailable (your homeserver does not support it)"
    );
    assert!(at(json!({
        "outcome": "complete", "rooms_cached": 1, "completed_at": NOW_MS - 10,
        "expires_at": NOW_MS - 1, "state": "running"
    }))
    .ends_with("(may be out of date) (refreshing…)"));
    assert_eq!(
        at(json!({"outcome": "truncated", "rooms_cached": 2000})),
        "stopped early (page limit reached; 2000 rooms listed)"
    );
    assert_eq!(
        at(json!({"outcome": "truncated", "failure": "too_large", "rooms_cached": 3})),
        "stopped early (one room's entry was too large; 3 rooms listed)"
    );
    assert_eq!(
        at(json!({"outcome": "something_new"})),
        "unavailable (unrecognized status)"
    );
}

#[test]
fn join_servers_are_valid_distinct_and_capped() {
    let via = [
        "x.example",
        "",
        "x.example",
        "bad name",
        "y.example:8448",
        "z",
        "w",
    ]
    .map(str::to_owned);
    assert_eq!(join_via(&via), ["x.example", "y.example:8448", "z"]);
}

// --- Filter (the `/whereami` member-filter conventions) ---

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

async fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
}

/// The room IDs the list shows, in order.
fn shown(app: &App) -> Vec<String> {
    let state = state(app);
    state
        .visible(&app.rooms.rooms)
        .into_iter()
        .map(|index| state.rows()[index].room_id.clone())
        .collect()
}

fn with_alias(name: &str, alias: &str) -> Value {
    let mut found = discovered(name);
    found["canonical_alias"] = json!(alias);
    found
}

/// The standard three children plus a discovered one with an accented name
/// and an alias that shares nothing with it.
fn four_children() -> Vec<Value> {
    let mut children = three_children();
    children.push(child(
        "!lake:srv",
        false,
        with_alias("Lac Léman", "#geneva-lake:srv"),
    ));
    children
}

#[tokio::test]
async fn the_filter_matches_titles_aliases_and_ids_ignoring_case_and_accents() {
    let (mut app, _rx) = wired(app());
    let now = Instant::now();
    app.open_space_children(space_key());
    settle_list(&mut app, Ok(list(four_children(), None, 4)), now);

    app.handle_key(ctrl('f')).await;
    assert!(state(&app).filter_editing);
    assert!(crate::ui::space_children_popup_title(&app, 200).starts_with("Space  filter: "));

    let cases: [(&str, &[&str]); 6] = [
        // A discovered name, folded.
        ("LEMAN", &["!lake:srv"]),
        // A discovered alias.
        ("geneva", &["!lake:srv"]),
        // A joined child's room-list title and synced alias.
        ("talk", &["!river:srv"]),
        ("#river-talk", &["!river:srv"]),
        // A room ID, for a child with nothing else to show.
        ("quiet", &["!quiet:srv"]),
        // Every child's ID shares the server name.
        (
            ":srv",
            &["!river:srv", "!salmon:srv", "!quiet:srv", "!lake:srv"],
        ),
    ];
    for (query, expected) in cases {
        while !state(&app).filter.is_empty() {
            app.handle_key(key(KeyCode::Backspace)).await;
        }
        type_text(&mut app, query).await;
        assert_eq!(shown(&app), expected, "query {query:?}");
        assert_eq!(
            line(&text(&app), "Filter:"),
            format!("Filter: {} of 4 loaded children match", expected.len()),
        );
        // The selection is always a row the filter shows. It stays put while
        // its row still matches.
        let selected = state(&app).selected.clone().expect("a selection");
        assert!(
            expected.contains(&selected.as_str()),
            "{selected} for {query:?}"
        );
    }
}

#[tokio::test]
async fn movement_stays_on_matches_and_enter_and_esc_follow_whereami() {
    let (mut app, _rx, now) = loaded();
    app.handle_key(ctrl('f')).await;
    // "a" matches "River Talk" and "Salmon Count", not "!quiet:srv".
    type_text(&mut app, "a").await;
    assert_eq!(shown(&app), ["!river:srv", "!salmon:srv"]);

    // Movement keys move among matches while the prompt is open.
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Down)).await;
    assert_eq!(state(&app).selected.as_deref(), Some("!salmon:srv"));
    app.handle_key(key(KeyCode::Up)).await;
    assert_eq!(state(&app).selected.as_deref(), Some("!river:srv"));
    app.handle_key(key(KeyCode::Down)).await;

    // Enter keeps the query and leaves the prompt; it opens nothing.
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!state(&app).filter_editing);
    assert_eq!(state(&app).filter, "a");
    assert!(state(&app).preview.is_none());

    // A re-read keeps the filter. The selected child left the space, so the
    // selection moves to the first match.
    app.refresh_space_children(now);
    let mut fewer = three_children();
    fewer.remove(1);
    settle_list(&mut app, Ok(list(fewer, None, 2)), now);
    assert_eq!(shown(&app), ["!river:srv"]);
    assert_eq!(state(&app).selected.as_deref(), Some("!river:srv"));
    app.refresh_space_children(now);
    settle_list(&mut app, Ok(list(three_children(), None, 3)), now);

    // Enter then opens the selection, and Esc from the preview comes back
    // to the filtered list.
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        state(&app).preview.as_ref().map(|p| p.room_id.as_str()),
        Some("!salmon:srv")
    );
    assert_eq!(app.space_children_filter(), None);
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(state(&app).preview.is_none());
    assert_eq!(shown(&app), ["!river:srv", "!salmon:srv"]);
    assert_eq!(app.space_children_filter(), Some("a"));

    // The first Esc in the list clears the filter; the second closes.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.space_children_popup_is_open());
    assert_eq!(state(&app).filter, "");
    assert_eq!(shown(&app).len(), 3);
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(!app.space_children_popup_is_open());
}

#[tokio::test]
async fn an_empty_prompt_closes_at_once_and_reopening_starts_unfiltered() {
    let (mut app, _rx, _now) = loaded();
    app.handle_key(ctrl('f')).await;
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(!app.space_children_popup_is_open());

    app.open_space_children(space_key());
    app.handle_key(ctrl('f')).await;
    type_text(&mut app, "salmon").await;
    assert_eq!(shown(&app), ["!salmon:srv"]);
    // `/space` again, as from the composer: the full list, no prompt.
    app.open_space_children(space_key());
    assert_eq!(state(&app).filter, "");
    assert!(!state(&app).filter_editing);
    assert_eq!(shown(&app).len(), 3);

    // Whitespace alone is not kept as a filter.
    app.handle_key(ctrl('f')).await;
    type_text(&mut app, "  ").await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(state(&app).filter, "");
    assert_eq!(app.space_children_filter(), None);
}

#[tokio::test]
async fn with_no_loaded_match_down_loads_the_next_page() {
    let unnamed: Vec<Value> = (0..50)
        .map(|n| child(&format!("!r{n}:srv"), false, Value::Null))
        .collect();
    let mut stub = Stub::new(vec![
        Reply::ok(page(unnamed, Some("c1"), 51)),
        Reply::ok(page(
            vec![child("!salmon:srv", false, discovered("Salmon Count"))],
            None,
            51,
        )),
    ])
    .await;
    let (mut app, mut rx) = wired(app_with(stub.client.clone()));
    app.open_space_children(space_key());
    stub.request().await;
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);

    app.handle_key(ctrl('f')).await;
    type_text(&mut app, "salmon").await;
    let lines = text(&app);
    assert_eq!(
        line(&lines, "Filter:"),
        "Filter: 0 of 50 loaded children match"
    );
    assert!(lines.iter().any(|l| l == "No loaded child matches."));
    assert!(lines
        .iter()
        .any(|l| l == "Press Down to load more children."));

    // Typing reads nothing; Down does, without enrichment.
    assert!(state(&app).read.request.is_none());
    app.handle_key(key(KeyCode::Down)).await;
    assert!(text(&app).iter().any(|l| l == "Loading more children…"));
    let request = stub.request().await;
    assert_eq!(
        target(&request),
        format!("{}?limit=50&enrich=false&cursor=c1", hierarchy_path())
    );
    let outcome = next_outcome(&mut rx).await;
    app.apply_space_children_outcome_at(outcome, Instant::now(), NOW_MS);
    assert_eq!(shown(&app), ["!salmon:srv"]);
    assert_eq!(state(&app).selected.as_deref(), Some("!salmon:srv"));
    assert_eq!(
        line(&text(&app), "Filter:"),
        "Filter: 1 of 51 loaded children match"
    );
}

#[tokio::test]
async fn pasted_filter_text_drops_controls_and_stops_at_the_cap() {
    let (mut app, _rx, _now) = loaded();
    // No prompt yet: a paste does not reach the filter.
    app.handle_paste("salmon".to_owned());
    assert_eq!(state(&app).filter, "");

    app.handle_key(ctrl('f')).await;
    app.handle_paste("Sal\nmon".to_owned());
    assert_eq!(state(&app).filter, "Salmon");
    assert_eq!(shown(&app), ["!salmon:srv"]);

    app.handle_paste("x".repeat(2 * MEMBER_FILTER_MAX_CHARS));
    assert_eq!(state(&app).filter.chars().count(), MEMBER_FILTER_MAX_CHARS);

    // The letter bound to find is typed, not taken as the shortcut, while
    // the prompt is open.
    app.shortcuts.find = crate::config::KeyBinding::from_spec("x");
    app.handle_key(key(KeyCode::Backspace)).await;
    app.handle_key(key(KeyCode::Char('x'))).await;
    assert!(state(&app).filter.ends_with('x'));
    assert_eq!(state(&app).filter.chars().count(), MEMBER_FILTER_MAX_CHARS);
}

#[test]
fn the_filter_title_keeps_its_hint_when_the_query_is_long() {
    let mut app = app();
    app.open_space_children(space_key());
    let state = app.space_children.state.as_mut().expect("popup state");
    state.list = Some(list(three_children(), None, 3));
    state.filter_editing = true;
    state.filter = "a very long query that will not fit in a narrow popup".to_owned();

    let title = crate::ui::space_children_popup_title(&app, 70);
    assert!(Line::from(title.clone()).width() <= 70, "{title:?}");
    assert!(title.starts_with("Space  filter: a "), "{title:?}");
    assert!(
        title.ends_with(" (Esc clears, Up/Down select)"),
        "{title:?}"
    );

    // Without a filter the title names the find shortcut.
    let state = app.space_children.state.as_mut().expect("popup state");
    state.filter_editing = false;
    state.filter.clear();
    assert!(crate::ui::space_children_popup_title(&app, 200).contains("Ctrl-F filter"));
}
