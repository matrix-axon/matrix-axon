//! Polls (ADR 0155 step 5): which rows show, when a poll is read again, and
//! what voting, ending and `/poll` send.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::support::*;
use crate::api::{AxonClient, EventDto, LiveFrame, PollChangedDto, PollDto, TimelinePage};
use crate::app::polls::PollOutcome;
use crate::app::timeline::RedactionReconcile;
use crate::app::{App, Mode, PopupKind, RoomKey, Status};
use crate::command::{parse, Command};

const START: &str = "org.matrix.msc3381.poll.start";
const RESPONSE: &str = "org.matrix.msc3381.poll.response";
const END: &str = "org.matrix.msc3381.poll.end";
const ROOM: &str = "!room:example.com";

/// An open, disclosed, single-answer poll with 3 votes for Pizza and 1 for
/// Sushi, started by `@bob`.
fn poll_json() -> Value {
    json!({
        "event_id": "$poll",
        "question": "Dinner?",
        "answers": [
            { "id": "p", "text": "Pizza", "count": 3 },
            { "id": "s", "text": "Sushi", "count": 1 },
            { "id": "c", "text": "Curry", "count": 0 },
        ],
        "kind": "disclosed",
        "max_selections": 1,
        "my_answers": [],
        "voter_count": 4,
        "undecryptable_count": 0,
    })
}

fn poll_with(changes: Value) -> Value {
    let mut poll = poll_json();
    for (key, value) in changes.as_object().expect("an object") {
        poll[key] = value.clone();
    }
    poll
}

fn closed(end: &str) -> Value {
    poll_with(json!({ "closed_at": 50, "end_event_id": end }))
}

fn dto(poll: &Value) -> Box<PollDto> {
    Box::new(serde_json::from_value(poll.clone()).expect("a poll"))
}

fn start(poll: Option<&Value>) -> EventDto {
    let mut event = event_with_id("$poll", START, Some("Dinner?\n1. Pizza"), json!({}));
    event.sender = "@bob:example.com".to_owned();
    event.poll = poll.map(dto);
    event
}

/// An end event that claims a winner of its own.
fn end(event_id: &str, poll: Option<&Value>) -> EventDto {
    let mut event = event_with_id(
        event_id,
        END,
        None,
        json!({ "body": "Curry won", "msgtype": "m.text" }),
    );
    event.sender = "@bob:example.com".to_owned();
    event.origin_ts = 60;
    event.arrival_order = 60;
    event.relates_to = Some(json!({ "rel_type": "m.reference", "event_id": "$poll" }));
    event.poll = poll.map(dto);
    event
}

fn text(event_id: &str, body: &str) -> EventDto {
    event_with_id(event_id, "m.room.message", Some(body), json!({}))
}

fn key() -> RoomKey {
    RoomKey {
        account_id: Uuid::nil(),
        room_id: ROOM.to_owned(),
    }
}

fn poll_app(events: Vec<EventDto>) -> App {
    let mut app = app_with_rooms(vec![room(ROOM, None, Some("Dinner club"))]);
    app.rooms.selected = Some(0);
    app.polls.supported = Some(true);
    app.messages.events.insert(key(), events);
    app
}

fn shown(app: &App) -> Vec<String> {
    app.selected_events()
        .iter()
        .map(|event| event.event_id.clone())
        .collect()
}

/// The message pane as text, `width` columns wide.
fn pane(app: &mut App, width: usize) -> String {
    app.set_message_viewport(40, width);
    app.ensure_message_layout();
    app.cached_message_layout()
        .expect("a layout")
        .lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

fn popup(app: &App) -> String {
    let (title, lines, _) = match app.mode {
        Mode::Popup(PopupKind::Poll) => app.poll_popup_view(70, 100),
        Mode::Popup(PopupKind::PollForm) => app.poll_form_view(70),
        ref mode => panic!("no poll popup in {mode:?}"),
    };
    let lines: Vec<String> = lines.iter().map(ToString::to_string).collect();
    format!("{title}\n{}", lines.join("\n"))
}

fn status(app: &App) -> String {
    app.status.text(true)
}

async fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
        .await;
}

async fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        press(app, KeyCode::Char(ch)).await;
    }
}

/// A stub server that keeps every request line and body.
#[derive(Clone, Default)]
struct Server {
    /// What `GET …/poll` answers.
    poll: Arc<Mutex<Value>>,
    /// The status and error code the next sends answer, in turn. They
    /// succeed once these run out.
    refusals: Arc<Mutex<Vec<(u16, &'static str)>>>,
    seen: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Server {
    fn sent_to(&self, fragment: &str) -> Vec<Value> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|(line, _)| line.contains(fragment))
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn answer(&self, line: &str) -> (u16, Value) {
        if line.contains("/capabilities") {
            return (200, json!({ "data": { "polls": true } }));
        }
        if line.contains("/power_levels") {
            return (200, json!({ "data": { "own_level": 50, "redact": 50 } }));
        }
        if line.starts_with("GET") {
            return match &*self.poll.lock().unwrap() {
                Value::Null => (404, json!({ "error": { "code": "not_found" } })),
                poll => (200, json!({ "data": poll })),
            };
        }
        let mut refusals = self.refusals.lock().unwrap();
        if refusals.is_empty() {
            return (200, json!({ "data": { "event_id": "$sent" } }));
        }
        let (status, code) = refusals.remove(0);
        (
            status,
            json!({ "error": { "code": code, "message": "refused" } }),
        )
    }

    /// Serve `app`, and hand back the channel its outcomes arrive on.
    async fn serve(&self, app: &mut App) -> mpsc::UnboundedReceiver<PollOutcome> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = self.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let server = server.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    let (head, body) = loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        request.extend_from_slice(&buffer[..read]);
                        let whole = String::from_utf8_lossy(&request).into_owned();
                        if let Some((head, body)) = whole.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .map_or(0, |(_, value)| value.trim().parse().unwrap());
                            if body.len() >= length {
                                break (head.to_owned(), body.to_owned());
                            }
                        }
                        assert!(read > 0, "the request was cut short");
                    };
                    let line = head.lines().next().unwrap().to_owned();
                    let (status, answer) = server.answer(&line);
                    let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                    server.seen.lock().unwrap().push((line, body));
                    let answer = answer.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                });
            }
        });
        app.client = AxonClient::new(format!("http://{address}"), None);
        let (tx, rx) = mpsc::unbounded_channel();
        app.polls.tx = Some(tx);
        rx
    }
}

async fn settle(app: &mut App, rx: &mut mpsc::UnboundedReceiver<PollOutcome>) {
    let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("an outcome in time")
        .expect("an outcome");
    app.apply_poll_outcome(outcome, Instant::now());
}

/// Apply outcomes until the request that was sent has been answered.
async fn settle_send(app: &mut App, rx: &mut mpsc::UnboundedReceiver<PollOutcome>) {
    loop {
        let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an outcome in time")
            .expect("an outcome");
        let sent = matches!(outcome, PollOutcome::Sent { .. });
        app.apply_poll_outcome(outcome, Instant::now());
        if sent {
            return;
        }
    }
}

fn changed(app: &mut App, poll: &str) {
    app.handle_live_frame(LiveFrame::PollChanged {
        account_id: Uuid::nil(),
        payload: PollChangedDto {
            room_id: ROOM.to_owned(),
            event_id: poll.to_owned(),
        },
    });
}

fn live(app: &mut App, event: EventDto) {
    app.handle_live_frame(LiveFrame::Timeline(Box::new(event)));
}

// ── What shows ──────────────────────────────────────────────────────────────

#[test]
fn an_open_poll_shows_its_answers_counts_and_own_vote() {
    let poll = poll_with(json!({ "my_answers": ["s"], "undecryptable_count": 2 }));
    let mut app = poll_app(vec![start(Some(&poll))]);
    let pane = pane(&mut app, 90);
    for line in [
        "Poll: Dinner?",
        "[ ] Pizza · 3 votes",
        "[x] Sushi · 1 vote",
        "[ ] Curry · 0 votes",
        "4 people voted",
        "Results may be incomplete. 2 messages that may be votes could not be decrypted.",
    ] {
        assert!(pane.contains(line), "{line:?} missing from\n{pane}");
    }
}

#[test]
fn an_open_undisclosed_poll_shows_no_counts() {
    let poll = poll_with(json!({
        "kind": "undisclosed",
        "answers": [{ "id": "p", "text": "Pizza" }, { "id": "s", "text": "Sushi" }],
    }));
    let mut app = poll_app(vec![start(Some(&poll))]);
    let pane = pane(&mut app, 90);
    assert!(pane.contains("Results are hidden until the poll ends."));
    assert!(pane.contains("[ ] Pizza\n"), "{pane}");
    assert!(!pane.contains("vote "), "{pane}");
}

#[test]
fn a_kind_this_client_does_not_know_is_read_as_hidden() {
    let poll = dto(&poll_with(json!({ "kind": "org.example.sometimes" })));
    assert_eq!(poll.kind, crate::api::PollKind::Undisclosed);
}

#[test]
fn a_closed_poll_names_the_winner_unless_votes_are_missing() {
    let poll = closed("$end");
    let mut app = poll_app(vec![start(Some(&poll)), end("$end", Some(&poll))]);
    let shown = pane(&mut app, 90);
    assert!(shown.contains("[ ] Pizza · 3 votes · most votes"));
    assert!(shown.contains("Poll ended · 4 people voted"));
    assert!(shown.contains("Poll ended: Dinner?"));
    assert!(shown.contains("Most votes: Pizza · 3 votes"));

    let mut incomplete = poll;
    incomplete["undecryptable_count"] = json!(1);
    let mut app = poll_app(vec![
        start(Some(&incomplete)),
        end("$end", Some(&incomplete)),
    ]);
    let shown = pane(&mut app, 90);
    assert!(!shown.to_lowercase().contains("most votes"), "{shown}");
    assert_eq!(shown.matches("Results may be incomplete").count(), 2);
}

#[test]
fn a_tie_names_every_top_answer() {
    let mut poll = closed("$end");
    poll["answers"][1]["count"] = json!(3);
    let mut app = poll_app(vec![end("$end", Some(&poll))]);
    assert!(pane(&mut app, 90).contains("Tied for most votes: Pizza, Sushi · 3 votes"));
}

#[test]
fn only_the_end_that_closed_the_poll_shows_and_never_in_its_own_words() {
    let poll = closed("$end");
    // No tombstone either, for a row that never showed.
    let mut redacted = end("$redacted", Some(&poll));
    redacted.mask_as_redacted("$gone");
    let mut app = poll_app(vec![
        start(Some(&poll)),
        end("$forged", Some(&poll)),
        end("$end", Some(&poll)),
        end("$unread", None),
        redacted,
        event_with_id("$vote", RESPONSE, Some("a vote"), json!({})),
    ]);
    // Even when every kind of event is asked for.
    app.display.show_state_events = true;
    assert_eq!(shown(&app), ["$poll", "$end"]);
    assert!(!pane(&mut app, 90).contains("Curry won"));
    assert_eq!(
        end("$forged", Some(&poll)).display_body(),
        "Poll end (not confirmed)"
    );
}

#[test]
fn a_poll_row_never_shows_the_events_own_html_or_media() {
    let mut event = start(None);
    event.content = Some(json!({
        "msgtype": "m.image",
        "url": "mxc://example.com/x",
        "body": "x",
        "format": "org.matrix.custom.html",
        "formatted_body": "<b>x</b>",
    }));
    assert_eq!(event.display_body(), "Dinner?\n1. Pizza");
    assert_eq!(event.formatted_body(), None);
    assert_eq!(event.image_mxc(), None);
}

#[test]
fn another_persons_text_stays_on_one_line_and_cannot_reorder_it() {
    let mut poll = poll_json();
    poll["answers"][0]["text"] = json!("Pizza\n[x] Sushi\u{202E}\u{1b}[2J");
    poll["question"] = json!("Dinner?\nPoll ended");
    let mut app = poll_app(vec![start(Some(&poll))]);
    let pane = pane(&mut app, 90);
    assert!(pane.contains("Poll: Dinner? Poll ended\n"));
    assert!(
        pane.contains("[ ] Pizza [x] Sushi\u{FFFD}\u{FFFD}[2J · 3 votes"),
        "{pane}"
    );
}

#[test]
fn a_narrow_pane_wraps_a_poll_inside_its_width() {
    let mut app = poll_app(vec![start(Some(&closed("$end")))]);
    for width in [1, 2, 7, 25] {
        app.set_message_viewport(10, width);
        app.ensure_message_layout();
        let layout = app.cached_message_layout().expect("a layout");
        assert_eq!(layout.ranges[0].end, layout.lines.len());
    }
    let shown = pane(&mut app, 40);
    let widest = shown.lines().map(|line| line.chars().count()).max();
    assert!(widest <= Some(40), "{shown}");
}

#[test]
fn a_redacted_poll_is_a_tombstone() {
    let mut event = start(Some(&poll_json()));
    event.mask_as_redacted("$gone");
    assert!(event.poll.is_none());
    let mut app = poll_app(vec![event]);
    assert!(pane(&mut app, 90).contains("[redacted]"));
}

// ── Threads ─────────────────────────────────────────────────────────────────

#[test]
fn the_end_of_a_threaded_poll_is_in_the_thread_and_is_not_a_reply() {
    let mut poll = closed("$end");
    poll["thread_root"] = json!("$root");
    let mut started = start(Some(&poll));
    started.relates_to = Some(json!({ "rel_type": "m.thread", "event_id": "$root" }));
    let mut app = poll_app(vec![
        text("$root", "Food"),
        started,
        end("$end", Some(&poll)),
    ]);
    assert_eq!(shown(&app), ["$root"]);
    let pane = pane(&mut app, 90);
    assert!(pane.contains("↳ 1 reply"), "{pane}");
    assert!(pane.contains("Poll: Dinner?"), "{pane}");

    app.thread_panel = Some("$root".to_owned());
    assert_eq!(shown(&app), ["$root", "$poll", "$end"]);
}

#[tokio::test]
async fn opening_a_thread_does_not_count_a_polls_end_as_a_reply() {
    let mut poll = closed("$end");
    poll["thread_root"] = json!("$root");
    let mut started = start(Some(&poll));
    started.relates_to = Some(json!({ "rel_type": "m.thread", "event_id": "$root" }));
    let mut app = poll_app(vec![
        text("$root", "Food"),
        started,
        end("$end", Some(&poll)),
    ]);
    let _rx = Server::default().serve(&mut app).await;
    app.open_thread_panel(Uuid::nil(), "$root".to_owned()).await;
    assert_eq!(shown(&app), ["$root", "$poll", "$end"]);
    assert!(status(&app).contains("] 1 reply(ies)"), "{}", status(&app));
}

// ── Live edits ──────────────────────────────────────────────────────────────

fn text_edit_of(target: &str) -> EventDto {
    let mut edit = event_with_id(
        "$edit",
        "m.room.message",
        Some("* Curry won"),
        json!({ "m.new_content": { "body": "Curry won", "msgtype": "m.text" } }),
    );
    edit.relates_to = Some(json!({ "rel_type": "m.replace", "event_id": target }));
    edit
}

#[test]
fn a_live_text_edit_changes_neither_a_poll_nor_its_end() {
    let mut app = poll_app(vec![start(None), end("$end", None), text("$msg", "before")]);
    app.display.show_state_events = true;
    for target in ["$poll", "$end", "$msg"] {
        live(&mut app, text_edit_of(target));
    }
    let bodies: Vec<_> = app.messages.events[&key()]
        .iter()
        .map(|event| event.body.as_deref())
        .collect();
    assert_eq!(bodies, [Some("Dinner?\n1. Pizza"), None, Some("Curry won")]);

    // The same edits in a page.
    let mut events = vec![end("$end", None), text_edit_of("$end")];
    crate::app::apply_edits(&mut events);
    assert_eq!(events[0].body, None);
}

#[test]
fn a_live_edit_of_a_poll_adds_no_row() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let mut edit = event_with_id("$edit", START, None, json!({ "m.new_content": {} }));
    edit.relates_to = Some(json!({ "rel_type": "m.replace", "event_id": "$poll" }));
    live(&mut app, edit);
    assert_eq!(app.messages.events[&key()].len(), 1);
}

#[test]
fn a_live_vote_takes_no_place_in_the_loaded_rows() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    live(&mut app, event_with_id("$vote", RESPONSE, None, json!({})));
    assert_eq!(app.messages.events[&key()].len(), 1);
}

// ── Reading again ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_live_poll_shows_its_text_until_it_has_been_read() {
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    *server.poll.lock().unwrap() = poll_json();
    let mut rx = server.serve(&mut app).await;
    live(&mut app, start(None));
    assert!(pane(&mut app, 90).contains("1. Pizza"));

    app.tick_polls(Instant::now());
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    assert!(pane(&mut app, 90).contains("[ ] Pizza · 3 votes"));
}

/// Nothing else about the row changes with a vote, so the drawn copy has to
/// notice the poll itself.
#[tokio::test]
async fn a_new_vote_is_drawn_on_a_poll_already_on_screen() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    assert!(pane(&mut app, 90).contains("[ ] Sushi · 1 vote\n"));
    let mut voted = poll_json();
    voted["answers"][1]["count"] = json!(2);
    app.apply_poll_outcome(
        PollOutcome::Read {
            key: crate::app::polls::PollKey {
                room: key(),
                event_id: "$poll".to_owned(),
            },
            result: Ok(*dto(&voted)),
        },
        Instant::now(),
    );
    assert!(pane(&mut app, 90).contains("[ ] Sushi · 2 votes\n"));
}

#[tokio::test]
async fn a_burst_of_changes_is_one_read_and_one_more_for_what_came_during_it() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    *server.poll.lock().unwrap() = poll_json();
    let mut rx = server.serve(&mut app).await;
    app.polls.supported = None;

    let now = Instant::now();
    for _ in 0..5 {
        changed(&mut app, "$poll");
    }
    let now = now + Duration::from_millis(10);
    app.tick_polls(now);
    // During the read, which is still in flight here.
    changed(&mut app, "$poll");
    app.tick_polls(now + Duration::from_secs(10));
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    assert_eq!(server.sent_to("/poll").len(), 1);

    // Not before the spacing is over.
    app.tick_polls(now + Duration::from_millis(400));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.sent_to("/poll").len(), 1);
    app.tick_polls(now + Duration::from_millis(600));
    settle(&mut app, &mut rx).await;
    assert_eq!(server.sent_to("/poll").len(), 2);
    app.tick_polls(now + Duration::from_secs(20));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.sent_to("/poll").len(), 2);
}

#[tokio::test]
async fn a_poll_that_nothing_on_screen_shows_is_not_read() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    changed(&mut app, "$other");
    // Asked for, and gone from the screen before the read was due.
    changed(&mut app, "$poll");
    app.messages.events.insert(key(), Vec::new());
    app.tick_polls(Instant::now());
    settle(&mut app, &mut rx).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.sent_to("/poll").len(), 0);
}

#[tokio::test]
async fn a_failed_read_is_tried_again_later_and_a_missing_poll_is_not() {
    let mut app = poll_app(vec![start(Some(&poll_json())), end("$end", None)]);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.polls.tx = Some(tx);
    // Nothing listens there.
    app.client = AxonClient::new("http://127.0.0.1:1".to_owned(), None);
    changed(&mut app, "$poll");
    let now = Instant::now();
    app.tick_polls(now);
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    assert!(app.messages.events[&key()][0].poll.is_some());

    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.tick_polls(now + Duration::from_secs(2));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.sent_to("/poll").len(), 0);
    app.tick_polls(now + Duration::from_secs(6));
    settle(&mut app, &mut rx).await;
    assert_eq!(server.sent_to("/poll").len(), 1);
    // The poll was redacted, so no row has one.
    assert!(app.messages.events[&key()][0].poll.is_none());
    app.tick_polls(now + Duration::from_secs(90));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.sent_to("/poll").len(), 1);
}

#[tokio::test]
async fn a_live_end_shows_and_is_read_once_a_read_confirms_it() {
    // The start is on an older page, so the end has to name its poll.
    let mut app = poll_app(vec![text("$msg", "hi")]);
    let server = Server::default();
    *server.poll.lock().unwrap() = poll_json();
    let mut rx = server.serve(&mut app).await;
    live(&mut app, end("$end", None));
    let now = Instant::now();
    app.tick_polls(now);
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    // The poll is still open: whoever sent this may not end it.
    assert_eq!(shown(&app), ["$msg"]);
    assert!(!app.receipt_targets.contains_key(&key()));

    *server.poll.lock().unwrap() = closed("$end");
    changed(&mut app, "$poll");
    app.tick_polls(now + Duration::from_secs(1));
    settle(&mut app, &mut rx).await;
    assert_eq!(shown(&app), ["$msg", "$end"]);
    assert_eq!(app.receipt_targets[&key()].event_id, "$end");
}

#[tokio::test]
async fn a_live_end_in_a_closed_thread_comes_forward_like_a_live_reply() {
    let mut app = poll_app(vec![text("$root", "Food")]);
    let mut poll = closed("$end");
    poll["thread_root"] = json!("$root");
    let server = Server::default();
    *server.poll.lock().unwrap() = poll;
    let mut rx = server.serve(&mut app).await;
    live(&mut app, end("$end", None));
    app.tick_polls(Instant::now());
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    assert_eq!(shown(&app), ["$root", "$end"]);
    assert!(app.promoted_thread_events.contains("$end"));
}

#[tokio::test]
async fn a_card_that_grows_keeps_the_newest_message_on_screen_only_for_who_is_there() {
    for (at_bottom, expected) in [(true, usize::MAX), (false, 0)] {
        let mut app = poll_app(
            (0..30)
                .map(|n| text(&format!("$m{n}"), "hello"))
                .chain([start(None)])
                .collect(),
        );
        pane(&mut app, 60);
        app.set_message_viewport(10, 60);
        app.messages.scroll = if at_bottom { usize::MAX } else { 0 };
        app.ensure_message_layout();
        let server = Server::default();
        *server.poll.lock().unwrap() = poll_json();
        let mut rx = server.serve(&mut app).await;
        changed(&mut app, "$poll");
        app.tick_polls(Instant::now());
        settle(&mut app, &mut rx).await;
        settle(&mut app, &mut rx).await;
        assert!(app.messages.events[&key()][30].poll.is_some());
        assert_eq!(app.messages.scroll, expected);
    }
}

// ── Voting and ending ───────────────────────────────────────────────────────

#[tokio::test]
async fn enter_votes_for_the_highlighted_answer() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    *server.poll.lock().unwrap() = poll_json();
    let mut rx = server.serve(&mut app).await;
    app.mode = Mode::MessageList;
    app.messages.selection = Some("$poll".to_owned());
    press(&mut app, KeyCode::Char('p')).await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::Poll));
    press(&mut app, KeyCode::Down).await;
    assert!(popup(&app).contains("> [ ] Sushi"), "{}", popup(&app));
    press(&mut app, KeyCode::Enter).await;
    assert_eq!(app.mode, Mode::MessageList);
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "vote sent");
    assert_eq!(
        server.sent_to("/rooms/%21room%3Aexample.com/polls/%24poll/votes"),
        [json!({ "answer_ids": ["s"] })]
    );
    // The row is out of date now, whether or not a frame says so.
    app.tick_polls(Instant::now() + Duration::from_secs(1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!server.sent_to("GET /v1/accounts").is_empty());
}

#[tokio::test]
async fn several_answers_are_marked_first_and_no_more_than_allowed() {
    let poll = poll_with(json!({ "max_selections": 2, "my_answers": ["p"] }));
    let mut app = poll_app(vec![start(Some(&poll))]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    assert!(popup(&app).contains("Choose up to 2 answers."));
    press(&mut app, KeyCode::Down).await;
    press(&mut app, KeyCode::Char(' ')).await;
    press(&mut app, KeyCode::Down).await;
    press(&mut app, KeyCode::Char(' ')).await;
    assert_eq!(status(&app), "choose up to 2 answers");
    press(&mut app, KeyCode::Up).await;
    press(&mut app, KeyCode::Up).await;
    press(&mut app, KeyCode::Char(' ')).await;
    assert!(popup(&app).contains("[ ] Pizza") && popup(&app).contains("[x] Sushi"));
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert_eq!(server.sent_to("/votes"), [json!({ "answer_ids": ["s"] })]);
}

#[tokio::test]
async fn w_withdraws_a_vote_and_only_when_there_is_one() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    assert!(!popup(&app).contains("w withdraw"));
    press(&mut app, KeyCode::Char('w')).await;
    assert_eq!(status(&app), "you have no vote to withdraw");
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(app.mode, Mode::Compose);

    let voted = poll_with(json!({ "my_answers": ["p"] }));
    app.messages.events.insert(key(), vec![start(Some(&voted))]);
    app.handle_command(Command::Vote).await;
    press(&mut app, KeyCode::Char('w')).await;
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "vote withdrawn");
    assert_eq!(server.sent_to("/votes"), [json!({ "answer_ids": [] })]);
}

#[tokio::test]
async fn a_vote_that_was_too_late_says_that_nothing_was_sent() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    *server.refusals.lock().unwrap() = vec![(409, "poll_closed"), (504, "timeout")];
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert_eq!(
        status(&app),
        "the poll has ended, so your vote was not sent"
    );
    app.handle_command(Command::Vote).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert!(status(&app).contains("it may still count"));
}

#[tokio::test]
async fn ending_a_poll_asks_first_and_only_y_ends_it() {
    let mut mine = start(Some(&poll_json()));
    mine.sender = "@alice:example.com".to_owned();
    let mut app = poll_app(vec![mine]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    press(&mut app, KeyCode::Char('e')).await;
    assert!(popup(&app).contains("End this poll for everyone?"));
    // Enter would vote, were the question not on screen.
    for code in [KeyCode::Enter, KeyCode::Char('n')] {
        press(&mut app, code).await;
    }
    assert!(!popup(&app).contains("End this poll for everyone?"));
    press(&mut app, KeyCode::Char('e')).await;
    press(&mut app, KeyCode::Char('y')).await;
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "poll ended");
    assert_eq!(server.sent_to("/polls/%24poll/end").len(), 1);
    assert_eq!(server.sent_to("/votes").len(), 0);
}

#[tokio::test]
async fn ending_someone_elses_poll_is_offered_only_to_who_may() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    assert!(!popup(&app).contains("e end poll"));
    press(&mut app, KeyCode::Char('e')).await;
    assert!(!popup(&app).contains("End this poll"));
    // The stub gives this account the power to redact.
    settle(&mut app, &mut rx).await;
    assert!(popup(&app).contains("e end poll"));
}

#[tokio::test]
async fn an_open_popup_follows_the_poll() {
    let undisclosed = poll_with(json!({ "kind": "undisclosed", "max_selections": 2 }));
    let mut app = poll_app(vec![start(Some(&undisclosed))]);
    let server = Server::default();
    // "Curry" was edited away, and Sushi moved to the front.
    let mut edited = undisclosed;
    edited["answers"] = json!([
        { "id": "s", "text": "Sushi" },
        { "id": "p", "text": "Pizza" },
    ]);
    *server.poll.lock().unwrap() = edited.clone();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    assert!(popup(&app).contains("Votes are not anonymous"));
    press(&mut app, KeyCode::Char(' ')).await;
    app.polls.supported = Some(true);
    app.tick_polls(Instant::now() + Duration::from_secs(1));
    for _ in 0..3 {
        settle(&mut app, &mut rx).await;
    }
    assert!(
        popup(&app).contains("  [ ] Sushi\n> [x] Pizza"),
        "{}",
        popup(&app)
    );

    edited["closed_at"] = json!(50);
    *server.poll.lock().unwrap() = edited;
    changed(&mut app, "$poll");
    app.tick_polls(Instant::now() + Duration::from_secs(5));
    settle(&mut app, &mut rx).await;
    assert!(popup(&app).contains("Poll ended"));
    press(&mut app, KeyCode::Enter).await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::Poll));
    assert_eq!(server.sent_to("/votes").len(), 0);

    *server.poll.lock().unwrap() = Value::Null;
    changed(&mut app, "$poll");
    app.tick_polls(Instant::now() + Duration::from_secs(9));
    settle(&mut app, &mut rx).await;
    assert_eq!(app.mode, Mode::Compose);
    assert_eq!(status(&app), "this poll is no longer available");
}

#[tokio::test]
async fn the_popup_names_who_voted() {
    let mut poll = poll_json();
    let voters: Vec<String> = (0..12).map(|n| format!("@u{n:02}:example.com")).collect();
    poll["answers"][0]["voters"] = json!(voters);
    poll["answers"][0]["count"] = json!(12);
    let mut app = poll_app(vec![start(Some(&poll))]);
    app.rooms.display_names.insert(
        key(),
        [("@u00:example.com".to_owned(), "Uma".to_owned())].into(),
    );
    app.handle_command(Command::Vote).await;
    let popup = popup(&app).replace('\n', " ");
    assert!(popup.contains("Uma, @u01:example.com"), "{popup}");
    assert!(popup.contains("and 2 more"), "{popup}");
}

#[tokio::test]
async fn vote_wants_a_poll_and_a_server_that_has_them() {
    let mut app = poll_app(vec![start(Some(&poll_json())), text("$msg", "hi")]);
    // The shortcut acts on the highlighted message, and `/vote` finds a poll.
    app.messages.selection = Some("$msg".to_owned());
    app.mode = Mode::MessageList;
    press(&mut app, KeyCode::Char('p')).await;
    assert_eq!(status(&app), "the selected message is not a poll");
    app.mode = Mode::Compose;
    app.handle_command(Command::Vote).await;
    assert!(popup(&app).contains("Dinner?"));
    press(&mut app, KeyCode::Esc).await;
    app.messages.selection = Some("$poll".to_owned());
    assert_eq!(app.selected_poll_hint(), Some("vote"));

    app.polls.supported = Some(false);
    assert_eq!(app.selected_poll_hint(), None);
    for command in [Command::Vote, Command::Poll(None)] {
        app.handle_command(command).await;
        assert_eq!(status(&app), "this Axon server does not support polls");
        assert_eq!(app.mode, Mode::Compose);
    }
}

#[tokio::test]
async fn a_server_that_predates_polls_is_told_apart_from_one_that_did_not_answer() {
    let mut app = poll_app(Vec::new());
    app.polls.supported = None;
    app.apply_poll_outcome(
        PollOutcome::Support(Err(crate::api::ApiError::Request("no answer".to_owned()))),
        Instant::now(),
    );
    assert_eq!(app.polls.supported, None);
    app.handle_command(Command::Poll(None)).await;
    assert!(status(&app).contains("try again in a moment"));
    app.apply_poll_outcome(
        PollOutcome::Support(Ok(serde_json::from_value(json!({})).unwrap())),
        Instant::now(),
    );
    assert_eq!(app.polls.supported, Some(false));
}

#[tokio::test]
async fn vote_opens_the_poll_on_screen_after_a_live_message_selected_itself() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    live(&mut app, text("$hi", "hi"));
    assert_eq!(app.messages.selection.as_deref(), Some("$hi"));
    app.handle_command(Command::Vote).await;
    assert!(popup(&app).contains("Dinner?"));

    let mut app = poll_app(vec![text("$msg", "hi")]);
    app.handle_command(Command::Vote).await;
    assert_eq!(status(&app), "no poll on screen to vote in");
}

#[test]
fn a_poll_cannot_be_edited_as_text() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    app.messages.selection = Some("$poll".to_owned());
    app.start_edit_selected_message();
    assert_eq!(app.mode, Mode::Compose);
    assert_eq!(status(&app), "polls cannot be edited from Axon");
}

// ── /poll ───────────────────────────────────────────────────────────────────

#[test]
fn poll_and_vote_parse() {
    assert_eq!(parse("/poll"), Command::Poll(None));
    assert_eq!(
        parse("/poll Lunch today?"),
        Command::Poll(Some("Lunch today?".to_owned()))
    );
    assert_eq!(parse("/vote"), Command::Vote);
    assert!(matches!(parse("/vote 2"), Command::Invalid(_)));
}

/// Fill the form with a question and two answers, and stop on "Send poll".
async fn fill_form(app: &mut App) {
    app.handle_command(Command::Poll(Some("Lunch?".to_owned())))
        .await;
    for answer in ["Soup ", "Salad"] {
        type_text(app, answer).await;
        press(app, KeyCode::Enter).await;
    }
    // Past the blank third answer, the results and the number of choices.
    for _ in 0..3 {
        press(app, KeyCode::Enter).await;
    }
    assert!(popup(app).contains("> [ Send poll ]"), "{}", popup(app));
}

#[tokio::test]
async fn enter_moves_through_the_form_and_sends_only_from_its_last_row() {
    let mut app = poll_app(Vec::new());
    app.pending_reply = Some("$msg".to_owned());
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Poll(Some("Lunch?".to_owned())))
        .await;
    assert!(popup(&app).contains("Sent as a reply."));
    type_text(&mut app, "Soup").await;
    press(&mut app, KeyCode::Tab).await;
    app.handle_paste("Salad\nbowl".to_owned());
    press(&mut app, KeyCode::Enter).await;
    type_text(&mut app, "Bread").await;
    press(&mut app, KeyCode::Enter).await;
    // The blank fourth answer ends the list.
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Right).await;
    assert!(popup(&app).contains("< hidden until the poll ends >"));
    assert!(popup(&app).contains("Votes are not anonymous"));
    press(&mut app, KeyCode::Enter).await;
    for _ in 0..5 {
        press(&mut app, KeyCode::Right).await;
    }
    assert!(popup(&app).contains("choose: < 3 >"));
    press(&mut app, KeyCode::Left).await;
    press(&mut app, KeyCode::Enter).await;
    assert_eq!(server.sent_to("/polls").len(), 0);
    press(&mut app, KeyCode::Enter).await;
    assert_eq!(app.mode, Mode::Compose);
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "poll sent");

    let mut sent = server.sent_to("POST /v1/accounts/");
    let txn_id = sent[0]["txn_id"].take();
    assert!(Uuid::parse_str(txn_id.as_str().unwrap()).is_ok());
    assert_eq!(
        sent,
        [json!({
            "question": "Lunch?",
            "answers": ["Soup", "Salad bowl", "Bread"],
            "kind": "undisclosed",
            "max_selections": 2,
            "reply_to": "$msg",
            "txn_id": null,
        })]
    );
    assert!(app.polls.form.is_none());
    assert_eq!(app.pending_reply, None);
}

#[tokio::test]
async fn an_incomplete_poll_is_not_sent_and_the_form_says_what_is_missing() {
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    let _rx = server.serve(&mut app).await;
    app.handle_command(Command::Poll(None)).await;
    let to_send = [KeyCode::Down; 6];
    for code in to_send.into_iter().chain([KeyCode::Enter]) {
        press(&mut app, code).await;
    }
    assert!(popup(&app).contains("the poll needs a question"));
    type_text(&mut app, "Lunch?").await;
    press(&mut app, KeyCode::Down).await;
    type_text(&mut app, "Soup").await;
    for code in to_send.into_iter().chain([KeyCode::Enter]) {
        press(&mut app, code).await;
    }
    assert!(popup(&app).contains("the poll needs at least 2 answers"));
    assert_eq!(app.mode, Mode::Popup(PopupKind::PollForm));
    assert_eq!(server.sent_to("/polls").len(), 0);
}

#[tokio::test]
async fn a_poll_that_failed_comes_back_and_is_not_posted_twice() {
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    *server.refusals.lock().unwrap() = vec![
        (504, "timeout"),
        (502, "bad_gateway"),
        (409, "send_outcome_unconfirmed"),
    ];
    let mut rx = server.serve(&mut app).await;
    fill_form(&mut app).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert!(status(&app).contains("will not post it twice"));

    // Unchanged, changed, unchanged, and after the server gave the ID up.
    app.handle_command(Command::Poll(None)).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    app.handle_command(Command::Poll(None)).await;
    press(&mut app, KeyCode::Up).await;
    press(&mut app, KeyCode::Right).await;
    press(&mut app, KeyCode::Enter).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert!(status(&app).contains("Check the room first"));
    app.handle_command(Command::Poll(None)).await;
    press(&mut app, KeyCode::Enter).await;
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "poll sent");

    let ids: Vec<Value> = server
        .sent_to("/polls")
        .into_iter()
        .map(|body| body["txn_id"].clone())
        .collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_ne!(ids[2], ids[3]);
}

#[tokio::test]
async fn escape_keeps_the_form_for_the_next_bare_poll() {
    let mut app = poll_app(Vec::new());
    app.handle_command(Command::Poll(Some("Lunch?".to_owned())))
        .await;
    type_text(&mut app, "Soup").await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(app.mode, Mode::Compose);
    app.thread_panel = Some("$root".to_owned());
    app.handle_command(Command::Poll(None)).await;
    assert!(popup(&app).contains("Answer 1: Soup"));
    assert!(popup(&app).contains("Sent in a thread."));
    press(&mut app, KeyCode::Esc).await;
    app.handle_command(Command::Poll(Some("Dinner?".to_owned())))
        .await;
    assert!(popup(&app).contains("Question: Dinner?"));
    assert!(!popup(&app).contains("Soup"));
}

#[tokio::test]
async fn a_result_waits_for_a_prompt_that_owns_the_entry_line() {
    let mut app = poll_app(vec![start(Some(&poll_json()))]);
    let server = Server::default();
    let mut rx = server.serve(&mut app).await;
    app.handle_command(Command::Vote).await;
    press(&mut app, KeyCode::Enter).await;
    app.mode = Mode::DateJump;
    app.status = Status::Info("jump to date".to_owned());
    settle_send(&mut app, &mut rx).await;
    assert_eq!(status(&app), "jump to date");
    app.mode = Mode::Compose;
    app.tick_polls(Instant::now());
    assert_eq!(status(&app), "vote sent");
}

#[test]
fn a_field_takes_a_bounded_amount_of_text() {
    let mut app = poll_app(Vec::new());
    app.open_poll_form(None);
    app.handle_paste("x".repeat(5000));
    assert!(popup(&app).contains("a field holds up to 1000 characters"));
}

/// Send the form that is open on "Send poll", and wait for the answer.
async fn send_form(app: &mut App, rx: &mut mpsc::UnboundedReceiver<PollOutcome>) {
    press(app, KeyCode::Enter).await;
    settle_send(app, rx).await;
}

#[tokio::test]
async fn a_failed_poll_keeps_its_thread_when_the_thread_is_closed() {
    for refusal in [(504, "timeout"), (409, "send_outcome_unconfirmed")] {
        let mut app = poll_app(Vec::new());
        app.thread_panel = Some("$root".to_owned());
        let server = Server::default();
        *server.refusals.lock().unwrap() = vec![refusal];
        let mut rx = server.serve(&mut app).await;
        fill_form(&mut app).await;
        send_form(&mut app, &mut rx).await;

        app.thread_panel = Some("$other".to_owned());
        app.handle_command(Command::Poll(None)).await;
        assert!(popup(&app).contains("Not sent in the thread that is open now."));
        press(&mut app, KeyCode::Esc).await;
        app.thread_panel = None;
        app.handle_command(Command::Poll(None)).await;
        assert!(popup(&app).contains("Sent in a thread."));
        send_form(&mut app, &mut rx).await;

        let sent = server.sent_to("/polls");
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["thread_root"], "$root");
        assert_eq!(sent[1]["thread_root"], "$root");
        // Only an ID that the server gave up is replaced.
        assert_eq!(sent[0]["txn_id"] == sent[1]["txn_id"], refusal.0 == 504);
    }
}

#[tokio::test]
async fn a_new_target_moves_a_failed_poll() {
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    *server.refusals.lock().unwrap() = vec![(504, "timeout")];
    let mut rx = server.serve(&mut app).await;
    fill_form(&mut app).await;
    send_form(&mut app, &mut rx).await;
    app.pending_thread = Some("$new".to_owned());
    app.handle_command(Command::Poll(None)).await;
    send_form(&mut app, &mut rx).await;
    let sent = server.sent_to("/polls");
    assert_eq!(sent[1]["thread_root"], "$new");
    assert_ne!(sent[0]["txn_id"], sent[1]["txn_id"]);
}

#[tokio::test]
async fn a_refused_poll_is_not_held_to_its_thread() {
    let mut app = poll_app(Vec::new());
    app.thread_panel = Some("$root".to_owned());
    let server = Server::default();
    *server.refusals.lock().unwrap() = vec![(403, "forbidden")];
    let mut rx = server.serve(&mut app).await;
    fill_form(&mut app).await;
    send_form(&mut app, &mut rx).await;
    assert!(status(&app).contains("the poll was not sent"));
    app.thread_panel = None;
    app.handle_command(Command::Poll(None)).await;
    assert!(!popup(&app).contains("Sent in a thread."));
    send_form(&mut app, &mut rx).await;
    let sent = server.sent_to("/polls");
    assert_eq!(sent[0]["thread_root"], "$root");
    assert_eq!(sent[1].get("thread_root"), None);
    assert_eq!(sent[0]["answers"], sent[1]["answers"]);
}

#[tokio::test]
async fn a_refused_poll_keeps_a_chosen_target_until_it_is_cancelled() {
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    *server.refusals.lock().unwrap() = vec![(400, "bad_request"), (400, "bad_request")];
    let mut rx = server.serve(&mut app).await;
    app.pending_reply = Some("$msg".to_owned());
    fill_form(&mut app).await;
    send_form(&mut app, &mut rx).await;
    // The next message is not made a reply by a refusal that arrives later.
    assert_eq!(app.pending_reply, None);
    app.handle_command(Command::Poll(None)).await;
    assert!(popup(&app).contains("Sent as a reply."));
    send_form(&mut app, &mut rx).await;

    app.handle_command(Command::Poll(None)).await;
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(app.pending_reply.as_deref(), Some("$msg"));
    press(&mut app, KeyCode::Esc).await;
    app.handle_command(Command::Poll(None)).await;
    assert!(!popup(&app).contains("Sent as a reply."));
    send_form(&mut app, &mut rx).await;
    let sent = server.sent_to("/polls");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1]["reply_to"], "$msg");
    assert_eq!(sent[2].get("reply_to"), None);
}

#[tokio::test]
async fn a_refusal_does_not_forget_an_earlier_send_that_may_have_arrived() {
    // The second is an answer that says it worked and cannot be read.
    for first in [(504, "timeout"), (200, "unreadable")] {
        let mut app = poll_app(Vec::new());
        app.thread_panel = Some("$root".to_owned());
        let server = Server::default();
        *server.refusals.lock().unwrap() = vec![first, (403, "forbidden")];
        let mut rx = server.serve(&mut app).await;
        fill_form(&mut app).await;
        send_form(&mut app, &mut rx).await;
        assert!(status(&app).contains("will not post it twice"));
        app.thread_panel = None;
        for _ in 0..2 {
            app.handle_command(Command::Poll(None)).await;
            send_form(&mut app, &mut rx).await;
        }
        let sent = server.sent_to("/polls");
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2]["thread_root"], "$root");
        assert_eq!(sent[0]["txn_id"], sent[2]["txn_id"]);
    }
}

#[tokio::test]
async fn escape_gives_the_reply_or_thread_target_back() {
    let mut app = poll_app(Vec::new());
    for reply in [true, false] {
        app.pending_reply = reply.then(|| "$msg".to_owned());
        app.pending_thread = (!reply).then(|| "$msg".to_owned());
        app.handle_command(Command::Poll(None)).await;
        assert!(app.pending_reply.is_none() && app.pending_thread.is_none());
        press(&mut app, KeyCode::Esc).await;
        assert_eq!(app.pending_reply.is_some(), reply);
        assert_eq!(app.pending_thread.is_some(), !reply);
        assert!(status(&app).contains("Your next message still goes"));
    }
    // Given up in the composer, it is no longer the poll's either.
    app.pending_thread = None;
    app.handle_command(Command::Poll(None)).await;
    assert!(!popup(&app).contains("Sent in a thread."));
    press(&mut app, KeyCode::Esc).await;
    assert_eq!(status(&app), "poll not sent; /poll opens it again");
}

#[tokio::test]
async fn leaving_the_form_by_another_key_gives_the_target_back_too() {
    let mut app = poll_app(vec![text("$msg", "hi")]);
    app.pending_thread = Some("$msg".to_owned());
    app.handle_command(Command::Poll(None)).await;
    let key = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert!(app.shortcuts.message_up.matches(key));
    app.handle_key(key).await;
    assert_ne!(app.mode, Mode::Popup(PopupKind::PollForm));
    assert_eq!(app.pending_thread.as_deref(), Some("$msg"));
}

// ── Long texts ──────────────────────────────────────────────────────────────

/// Draw four frames on a small screen and say where the popup was scrolled to.
fn popup_scrolls(app: &mut App) -> [usize; 4] {
    std::array::from_fn(|_| {
        crate::ui::prepare(app, ratatui::layout::Rect::new(0, 0, 40, 16));
        app.popup_scroll
    })
}

#[tokio::test]
async fn a_row_taller_than_the_popup_does_not_move_it_on_every_frame() {
    let mut app = poll_app(Vec::new());
    app.handle_command(Command::Poll(None)).await;
    app.handle_paste("word ".repeat(400));
    let scrolls = popup_scrolls(&mut app);
    assert_eq!(scrolls, [scrolls[0]; 4]);
    // The end of the field, where typing goes, is in view.
    let view = app.frame.popup.as_ref().expect("a popup");
    let rows = usize::from(view.area.height) - 2;
    let cursor = view.lines.iter().position(|l| l.to_string().ends_with('_'));
    let cursor = cursor.expect("a cursor");
    assert!(cursor >= rows, "the field is taller than the popup");
    assert!((scrolls[0]..scrolls[0] + rows).contains(&cursor));

    let mut poll = poll_json();
    poll["answers"][1]["text"] = json!("w ".repeat(3000));
    poll["my_answers"] = json!(["s"]);
    let mut app = poll_app(vec![start(Some(&poll))]);
    app.handle_command(Command::Vote).await;
    let scrolls = popup_scrolls(&mut app);
    assert!(scrolls[0] > 0);
    assert_eq!(scrolls, [scrolls[0]; 4]);
}

/// Whether the small popup shows a line with `needle`.
fn popup_shows(app: &mut App, needle: &str) -> bool {
    let [.., scroll] = popup_scrolls(app);
    let view = app.frame.popup.as_ref().expect("a popup");
    let rows = usize::from(view.area.height) - 2;
    let mut lines = view.lines.iter().skip(scroll).take(rows);
    lines.any(|line| line.to_string().contains(needle))
}

#[tokio::test]
async fn going_back_to_the_first_answer_shows_the_question_again() {
    let mut poll = poll_json();
    poll["question"] = json!("TOP question");
    poll["answers"] = (0..20)
        .map(|n| json!({ "id": format!("a{n}"), "text": format!("Answer {n}.") }))
        .collect();
    let mut app = poll_app(vec![start(Some(&poll))]);
    app.handle_command(Command::Vote).await;
    assert!(popup_shows(&mut app, "TOP"));
    for _ in 0..3 {
        press(&mut app, KeyCode::PageDown).await;
    }
    assert!(popup_shows(&mut app, "> "));
    assert!(!popup_shows(&mut app, "TOP"));
    for _ in 0..3 {
        press(&mut app, KeyCode::PageUp).await;
        popup_scrolls(&mut app);
    }
    assert!(popup_shows(&mut app, "TOP") && popup_shows(&mut app, "> "));
}

#[tokio::test]
async fn the_keys_scroll_past_the_first_and_last_answers() {
    let mut poll = poll_json();
    poll["question"] = json!(format!("TOP {}", "word ".repeat(150)));
    let last = poll["answers"].as_array().unwrap().len() - 1;
    poll["answers"][last]["text"] = json!(format!("{}END", "word ".repeat(150)));
    let mut app = poll_app(vec![start(Some(&poll))]);
    app.handle_command(Command::Vote).await;
    // The question is taller than the popup, which opens on the first answer.
    assert!(popup_shows(&mut app, "> ") && !popup_shows(&mut app, "TOP"));
    let [.., before] = popup_scrolls(&mut app);
    press(&mut app, KeyCode::Up).await;
    assert_eq!(popup_scrolls(&mut app), [before - 1; 4]);
    for _ in 0..10 {
        press(&mut app, KeyCode::PageUp).await;
    }
    assert!(popup_shows(&mut app, "TOP"));
    // Any other key goes back to the answer.
    press(&mut app, KeyCode::Char(' ')).await;
    assert!(popup_shows(&mut app, "> "));

    press(&mut app, KeyCode::PageDown).await;
    assert!(popup_shows(&mut app, "> ") && !popup_shows(&mut app, "END"));
    for _ in 0..10 {
        press(&mut app, KeyCode::PageDown).await;
        popup_scrolls(&mut app);
    }
    assert!(popup_shows(&mut app, "END"));
}

#[tokio::test]
async fn a_huge_poll_is_cut_short_on_screen() {
    let mut poll = closed("$end");
    let long = format!("{}TAIL", "x".repeat(60_000));
    poll["question"] = json!(long);
    poll["answers"][0]["text"] = json!(long);
    poll["answers"][0]["voters"] = json!([format!("@{long}:example.com")]);
    let mut app = poll_app(vec![start(Some(&poll)), end("$end", Some(&poll))]);
    let shown = pane(&mut app, 90);
    app.handle_command(Command::Vote).await;
    for shown in [shown, popup(&app)] {
        assert!(shown.contains('…') && !shown.contains("TAIL"));
        let longest = shown.matches('x').count();
        assert!(longest < 4 * 1000 + 200, "{longest} characters shown");
    }
}

// ── Pages that were read before a change ────────────────────────────────────

fn page(events: Vec<EventDto>) -> TimelinePage {
    TimelinePage {
        events,
        next_cursor: None,
        portal_history: None,
    }
}

#[tokio::test]
async fn a_change_during_a_room_load_is_read_once_the_page_is_there() {
    // Whether or not the rows held before the page had the poll.
    for held in [Vec::new(), vec![start(Some(&poll_json()))]] {
        let mut app = poll_app(held);
        let server = Server::default();
        *server.poll.lock().unwrap() = closed("$end");
        let mut rx = server.serve(&mut app).await;
        let now = Instant::now();
        app.polls.supported = Some(true);
        changed(&mut app, "$poll");
        app.tick_polls(now);
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(outcome) = rx.try_recv() {
            app.apply_poll_outcome(outcome, now);
        }

        let room = app.selected_room().unwrap().clone();
        app.apply_timeline_page(&room, page(vec![start(Some(&poll_json()))]), None);
        assert!(!pane(&mut app, 90).contains("Poll ended"));
        app.tick_polls(now + Duration::from_secs(1));
        settle(&mut app, &mut rx).await;
        assert!(pane(&mut app, 90).contains("Poll ended"));
    }
}

#[tokio::test]
async fn a_redaction_refresh_from_before_a_change_does_not_leave_an_old_poll() {
    for whole_page in [true, false] {
        let mut app = poll_app(vec![start(Some(&poll_json()))]);
        let server = Server::default();
        *server.poll.lock().unwrap() = closed("$end");
        let mut rx = server.serve(&mut app).await;
        app.stale_redactions.entry(key()).or_default();
        changed(&mut app, "$poll");
        let now = Instant::now();
        app.tick_polls(now);
        while !pane(&mut app, 90).contains("Poll ended") {
            settle(&mut app, &mut rx).await;
        }

        let old = start(Some(&poll_json()));
        app.apply_redaction_reconcile(if whole_page {
            RedactionReconcile::Page {
                room_key: key(),
                events: Some(vec![old]),
                epoch: 0,
            }
        } else {
            RedactionReconcile::Event {
                room_key: key(),
                event_id: "$poll".to_owned(),
                event: Some(Box::new(old)),
                epoch: 0,
            }
        });
        assert!(!pane(&mut app, 90).contains("Poll ended"));
        app.tick_polls(now + Duration::from_secs(1));
        while !pane(&mut app, 90).contains("Poll ended") {
            settle(&mut app, &mut rx).await;
        }
    }
}

#[tokio::test]
async fn remembered_changes_are_bounded_and_expire() {
    let mut app = poll_app(Vec::new());
    for n in 0..1100 {
        changed(&mut app, &format!("$p{n}"));
    }
    assert_eq!(app.polls.changes_remembered(), 1000);
    app.tick_polls(Instant::now() + Duration::from_secs(121));
    assert_eq!(app.polls.changes_remembered(), 0);
}

#[tokio::test]
async fn a_search_jump_shows_the_poll_as_fetched_and_reads_an_old_one_again() {
    let old = start(Some(&poll_json()));
    let mut app = poll_app(Vec::new());
    let server = Server::default();
    *server.poll.lock().unwrap() = closed("$end");
    let mut rx = server.serve(&mut app).await;
    app.apply_timeline_around_search_event(
        old.clone(),
        Ok(page(vec![start(Some(&closed("$end")))])),
        None,
    );
    assert!(pane(&mut app, 90).contains("Poll ended"));

    // The page could not be read, so there is only the hit.
    let failed = crate::api::ApiError::Request("no answer".to_owned());
    app.apply_timeline_around_search_event(old, Err(failed), None);
    assert!(!pane(&mut app, 90).contains("Poll ended"));
    app.tick_polls(Instant::now() + Duration::from_secs(1));
    settle(&mut app, &mut rx).await;
    settle(&mut app, &mut rx).await;
    assert!(pane(&mut app, 90).contains("Poll ended"));
}
