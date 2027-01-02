//! Image packs (ADR 0156): rooms that only hold packs stay out of the lists,
//! and `/packs` against a stand-in server.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};

use super::support::*;
use crate::api::{LiveFrame, RoomTag};
use crate::app::bootstrap::BootstrapOutcome;
use crate::app::*;
use crate::command::parse;

const ALICE: &str = "@alice:example.com";
const ACCOUNT: Uuid = Uuid::from_u128(1);

// ── Rooms that only hold packs ─────────────────────────────────────────────

fn typed_room(room_id: &str, name: &str, room_type: Option<&str>) -> RoomDto {
    RoomDto {
        account_id: ACCOUNT,
        room_type: room_type.map(str::to_owned),
        ..room(room_id, None, Some(name))
    }
}

fn pack_room(room_id: &str, name: &str) -> RoomDto {
    typed_room(room_id, name, Some("com.beeper.image_pack"))
}

fn visible(app: &App) -> Vec<&str> {
    app.visible_room_indices()
        .into_iter()
        .map(|index| app.rooms.rooms[index].room_id.as_str())
        .collect()
}

#[test]
fn each_pack_room_type_is_hidden_and_other_types_are_not() {
    let app = app_with_rooms(vec![
        typed_room("!plain:hs", "Plain", None),
        typed_room("!a:hs", "A", Some("com.beeper.image_pack")),
        typed_room("!b:hs", "B", Some("m.image_pack")),
        typed_room("!c:hs", "C", Some("fi.mau.msc2545.image_pack")),
        typed_room("!call:hs", "Call", Some("org.example.call")),
    ]);
    assert_eq!(visible(&app), ["!plain:hs", "!call:hs"]);
}

#[test]
fn a_pack_room_is_not_a_target_or_an_unread_room() {
    let mut app = app_with_rooms(vec![
        pack_room("!packs:hs", "Stickers"),
        typed_room("!chat:hs", "Stickers", None),
    ]);
    // Its name would otherwise make the visible room's ambiguous.
    assert_eq!(
        app.resolve_room_target("Stickers"),
        RoomTargetResolution::Match(1)
    );
    assert_eq!(app.resolve_room_target("1"), RoomTargetResolution::Match(1));
    assert_eq!(
        app.resolve_room_target("!packs:hs"),
        RoomTargetResolution::Missing
    );

    for room in app.rooms.rooms.clone() {
        app.rooms.unread.insert(RoomKey::from(&room), 2);
    }
    app.room_filter = RoomFilter::Unread;
    assert_eq!(visible(&app), ["!chat:hs"]);
}

#[test]
fn a_space_lists_no_pack_room_and_does_not_show_for_one_alone() {
    let mut app = app_with_rooms(vec![
        typed_room("!work:hs", "Work", Some("m.space")),
        typed_room("!art:hs", "Art", Some("m.space")),
        typed_room("!chat:hs", "Chat", None),
        pack_room("!packs:hs", "Packs"),
    ]);
    for (space, children) in [
        ("!work:hs", vec!["!chat:hs"]),
        ("!art:hs", vec!["!packs:hs"]),
    ] {
        let mut state = spaces::ChildrenState::default();
        state.children = Some(children.into_iter().map(str::to_owned).collect());
        let space = RoomKey {
            account_id: ACCOUNT,
            room_id: space.to_owned(),
        };
        app.spaces.children.insert(space, state);
    }
    let spaces = |app: &App| {
        app.sidebar_rows(None)
            .into_iter()
            .filter(|row| matches!(row, spaces::SidebarRow::Space { .. }))
            .count()
    };
    assert_eq!((visible(&app), spaces(&app)), (vec!["!chat:hs"], 1));

    // Opened from a link, it is listed in its space until the user leaves it.
    app.prepare_room_selection(3);
    assert_eq!(spaces(&app), 2);
    assert!(visible(&app).contains(&"!packs:hs"));
    app.prepare_room_selection(2);
    assert_eq!((visible(&app), spaces(&app)), (vec!["!chat:hs"], 1));
}

#[test]
fn a_refresh_keeps_an_open_pack_room_but_never_opens_one() {
    let chat = typed_room("!chat:hs", "Chat", None);
    let packs = pack_room("!packs:hs", "Packs");
    let other = typed_room("!other:hs", "Other", None);

    let mut app = app_with_rooms(vec![packs.clone(), chat.clone()]);
    app.rooms.selected = Some(0);
    app.apply_room_refresh(vec![packs.clone(), chat.clone()]);
    assert_eq!(app.selected_room().unwrap().room_id, "!packs:hs");

    // The open room is gone, and the pack room has its place in the list.
    let mut app = app_with_rooms(vec![chat.clone(), other.clone()]);
    app.room_sort = RoomSort::AlphaAsc;
    app.rooms.selected = Some(0);
    let mut first = packs.clone();
    first.name = Some("AAA".to_owned());
    app.apply_room_refresh(vec![first, other]);
    assert_eq!(app.rooms.rooms[0].room_id, "!packs:hs");
    assert_eq!(app.selected_room().unwrap().room_id, "!other:hs");

    let mut app = app_with_rooms(Vec::new());
    app.apply_room_refresh(vec![packs]);
    assert!(app.selected_room().is_none());
}

#[test]
fn a_pack_rooms_threads_are_not_listed_as_unread() {
    let rooms = [
        typed_room("!chat:hs", "Chat", None),
        pack_room("!packs:hs", "Packs"),
    ];
    let mut app = app_with_rooms(rooms.to_vec());
    for room in &rooms {
        let thread = UnreadThread {
            root_event_id: "$root".to_owned(),
            unread_count: 1,
            latest_event_id: "$reply".to_owned(),
            latest_sender: "@bob:hs".to_owned(),
            latest_body: "reply".to_owned(),
            latest_ts: 1,
            recent: Vec::new(),
            counted: Default::default(),
        };
        app.unread_threads.insert(
            RoomKey::from(room),
            HashMap::from([("$root".to_owned(), thread)]),
        );
    }
    let titles: Vec<String> = app
        .unread_thread_entries()
        .into_iter()
        .map(|entry| entry.room_title)
        .collect();
    assert_eq!(titles, ["Chat"]);
}

#[test]
fn unpin_reaches_a_pinned_pack_room_after_any_listed_one() {
    let pinned = |mut room: RoomDto| {
        room.tags = vec![RoomTag {
            name: "m.favourite".to_owned(),
            order: Some(0.5),
        }];
        room
    };
    let mut app = app_with_rooms(vec![
        pinned(typed_room("!chat:hs", "Stickers", None)),
        pinned(pack_room("!same:hs", "Stickers")),
        pinned(pack_room("!packs:hs", "Packs")),
        pack_room("!loose:hs", "Loose"),
        pinned(pack_room("!one:hs", "Sea birds")),
        pinned(pack_room("!two:hs", "Seals")),
        pinned(pack_room("!three:hs", "99 balloons")),
        typed_room("!loud:hs", "Packs chat", None),
        typed_room("!quiet:hs", "Packs quiet", None),
    ]);
    let favourites = |app: &App| {
        let mut ids: Vec<String> = app
            .rooms
            .rooms
            .iter()
            .filter(|room| room.is_favourite())
            .map(|room| room.room_id.clone())
            .collect();
        ids.sort();
        ids
    };
    // The start of a name is enough when it is the only one, as for a listed
    // room, but a number is a row.
    app.unpin_room(Some("sea"));
    assert!(app
        .status
        .text(false)
        .starts_with("room name is ambiguous: "));
    app.unpin_room(Some("99"));
    assert_eq!(app.status.text(false), "room not found: 99");
    assert_eq!(favourites(&app).len(), 6);
    for name in ["sea b", "seals", "99 b"] {
        app.unpin_room(Some(name));
        app.tag_write_busy = false;
    }
    // Its whole name goes before the start of a listed room's.
    app.unpin_room(Some("packs"));
    assert_eq!(favourites(&app), ["!chat:hs", "!same:hs"]);
    app.unpin_room(Some("Stickers"));
    assert_eq!(favourites(&app), ["!same:hs"]);

    app.unpin_room(Some("Loose"));
    assert_eq!(app.status.text(false), "room not found: Loose");
    app.pin_room(Some("Loose"));
    assert_eq!(app.status.text(false), "room not found: Loose");
}

// ── /packs ─────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Script {
    /// `GET /v1/capabilities`; a `404` when unset, as from an older server.
    capabilities: Option<Value>,
    /// Answers to `GET …/image-packs` in turn. The last one repeats.
    lists: VecDeque<(u16, Value)>,
    /// Statuses for `PUT …/enabled` in turn, then `200`. 0 answers nothing.
    writes: VecDeque<u16>,
    requests: Vec<(String, Value)>,
}

type Shared = Arc<Mutex<Script>>;

fn answer(script: &mut Script, head: &str, sent: Value) -> (u16, Value) {
    let line = head.lines().next().unwrap().replace(" HTTP/1.1", "");
    script.requests.push((line.clone(), sent));
    let missing = || {
        (
            404,
            json!({ "error": { "code": "not_found", "message": "no" } }),
        )
    };
    if line == "GET /v1/capabilities" {
        return script
            .capabilities
            .clone()
            .map_or_else(missing, |data| (200, json!({ "data": data })));
    }
    if line == format!("GET /v1/accounts/{ACCOUNT}/image-packs") {
        return if script.lists.len() > 1 {
            script.lists.pop_front().unwrap()
        } else {
            script.lists.front().cloned().unwrap_or_else(missing)
        };
    }
    assert_eq!(
        line,
        format!("PUT /v1/accounts/{ACCOUNT}/image-packs/enabled")
    );
    match script.writes.pop_front().unwrap_or(200) {
        200 => (200, json!({ "data": {} })),
        status => (
            status,
            json!({ "error": { "code": "refused", "message": "no" } }),
        ),
    }
}

async fn serve(script: Shared) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (head, sent) = loop {
                let mut buffer = [0_u8; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "request ended early");
                bytes.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|length| length.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if sent.len() >= length {
                    break (
                        head.to_owned(),
                        serde_json::from_str(sent).unwrap_or_default(),
                    );
                }
            };
            let (status, body) = answer(&mut script.lock().unwrap(), &head, sent);
            if status == 0 {
                continue;
            }
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    format!("http://{address}")
}

fn pack(room_id: &str, state_key: &str, name: Option<&str>, enabled: bool) -> Value {
    json!({
        "room_id": room_id, "state_key": state_key, "event_id": "$e",
        "event_type": "m.room.image_pack", "display_name": name, "avatar_url": null,
        "attribution": null, "usage": ["emoticon", "sticker"], "image_count": 3,
        "images": null, "unusable_shortcodes": [], "own": false, "enabled": enabled,
        "can_edit": false, "partial": false,
    })
}

fn with(mut pack: Value, fields: Value) -> Value {
    pack.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    pack
}

fn listed(packs: Vec<Value>, unavailable: Value, partial: bool) -> (u16, Value) {
    (
        200,
        json!({ "data": { "packs": packs, "unavailable": unavailable, "partial": partial } }),
    )
}

struct Harness {
    app: App,
    outcomes: tokio::sync::mpsc::UnboundedReceiver<BootstrapOutcome>,
    script: Shared,
}

impl Harness {
    async fn new(lists: Vec<(u16, Value)>) -> Self {
        let script = Shared::default();
        {
            let mut script = script.lock().unwrap();
            script.capabilities =
                Some(json!({ "edit_url_previews": true, "image_pack_management": true }));
            script.lists = lists.into();
        }
        let mut app = App::new(
            AxonClient::new(serve(script.clone()).await, None),
            None,
            TuiConfig::test_default(),
            Picker::halfblocks(),
        );
        app.show_input_help = false;
        app.set_accounts(vec![account(ALICE, AccountState::Active)]);
        app.rooms.rooms = vec![
            typed_room("!chat:hs", "Chat", None),
            typed_room("!art:hs", "Art", None),
            pack_room("!mine:hs", "My emoji and stickers"),
        ];
        let (tx, outcomes) = tokio::sync::mpsc::unbounded_channel();
        app.set_bootstrap_sender(tx);
        Self {
            app,
            outcomes,
            script,
        }
    }

    async fn open(lists: Vec<(u16, Value)>) -> Self {
        let mut harness = Self::new(lists).await;
        harness.app.handle_command(parse("/packs")).await;
        harness.step().await;
        harness
    }

    /// Apply the next finished request.
    async fn step(&mut self) {
        let outcome =
            tokio::time::timeout(std::time::Duration::from_secs(10), self.outcomes.recv())
                .await
                .expect("a request should have finished")
                .unwrap();
        self.app.handle_bootstrap_outcome(outcome).await;
    }

    /// The next finished read and the next finished switch, whichever is first.
    async fn read_and_write(&mut self) -> (BootstrapOutcome, BootstrapOutcome) {
        let first = self.outcomes.recv().await.unwrap();
        let second = self.outcomes.recv().await.unwrap();
        let is_read = |outcome: &BootstrapOutcome| {
            matches!(
                outcome,
                BootstrapOutcome::ImagePacks(image_packs::ImagePacksOutcome::Read { .. })
            )
        };
        assert_ne!(is_read(&first), is_read(&second));
        if is_read(&first) {
            (first, second)
        } else {
            (second, first)
        }
    }

    async fn key(&mut self, code: KeyCode) {
        self.app
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE))
            .await;
    }

    /// The lines of the popup that are in view on a terminal this high.
    fn in_view(&mut self, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(150, height)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::prepare(&mut self.app, frame.area());
                crate::ui::draw(frame, &mut self.app);
            })
            .unwrap();
        terminal.backend().to_string()
    }

    /// The popup as drawn, without its border and blank ends.
    fn screen(&mut self) -> String {
        let mut terminal = Terminal::new(TestBackend::new(150, 40)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::prepare(&mut self.app, frame.area());
                crate::ui::draw(frame, &mut self.app);
            })
            .unwrap();
        let view = self.app.frame.popup.as_ref().expect("the popup is open");
        view.lines
            .iter()
            .map(|line| {
                let text: String = line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                text.trim_end().to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Only the lines of packs.
    fn rows(&mut self) -> Vec<String> {
        self.screen()
            .lines()
            .filter(|line| line.contains("[x]") || line.contains("[ ]"))
            .map(str::to_owned)
            .collect()
    }

    fn sent(&self) -> Vec<Value> {
        let script = self.script.lock().unwrap();
        let puts = script
            .requests
            .iter()
            .filter(|(line, _)| line.starts_with("PUT"));
        puts.map(|(_, body)| body.clone()).collect()
    }

    fn reads(&self) -> usize {
        let script = self.script.lock().unwrap();
        let reads = script
            .requests
            .iter()
            .filter(|(line, _)| line.ends_with("/image-packs"));
        reads.count()
    }
}

#[tokio::test]
async fn lists_own_packs_then_rooms_then_unavailable_ones() {
    let mut harness = Harness::new(vec![listed(
        vec![
            with(
                pack("", "", Some("Old set"), false),
                json!({ "room_id": null, "state_key": null, "usage": ["emoticon"] }),
            ),
            pack("!chat:hs", "", None, false),
            pack("!chat:hs", "b", Some("B\u{202e}ears"), true),
            with(
                pack("!art:hs", "", Some("Zebras"), false),
                json!({ "image_count": 1, "partial": true, "usage": ["sticker"] }),
            ),
            with(
                pack("!mine:hs", "uuid", Some("Cats"), true),
                json!({ "own": true }),
            ),
        ],
        json!([
            { "room_id": "!chat:hs", "state_key": "gone", "joined": true },
            { "room_id": "!left:hs", "state_key": "secret-key", "joined": false },
        ]),
        true,
    )])
    .await;
    harness.app.handle_command(parse("/packs")).await;
    assert!(harness.screen().contains("Loading packs…"));
    harness.step().await;

    let screen = harness.screen();
    let from = screen.find("Your packs").unwrap();
    assert_eq!(
        &screen[from..],
        "Your packs\n\
         > [x] Cats · 3 images · emoji and stickers\n  \
         [x] Old set · 3 images · emoji · always on\n\
         \n\
         From your rooms\n  \
         [ ] Zebras · 1 image · stickers · some images left out · Art\n  \
         [x] B\u{fffd}ears · 3 images · emoji and stickers · Chat\n  \
         [ ] Chat · 3 images · emoji and stickers\n\
         \n\
         Not available now\n  \
         [x] Chat · deleted, or has not synced yet\n  \
         [x] !left:hs · you are not in its room\n\
         \n\
         There are more packs than are listed here."
    );
    assert!(screen.starts_with("Packs for @alice:example.com\n"));
    assert!(!screen.contains("secret-key"));
}

#[tokio::test]
async fn a_switch_shows_at_once_and_is_sent_with_its_exact_key() {
    let mut harness = Harness::open(vec![
        listed(
            vec![pack("!chat:hs", "", Some("Bears"), false)],
            json!([]),
            false,
        ),
        listed(
            vec![pack("!chat:hs", "", Some("Bears"), true)],
            json!([]),
            false,
        ),
    ])
    .await;
    harness.key(KeyCode::Enter).await;
    let saving = ["> [x] Bears · 3 images · emoji and stickers · Chat (saving…)"];
    assert_eq!(harness.rows(), saving);
    harness.step().await;
    let saved = ["> [x] Bears · 3 images · emoji and stickers · Chat"];
    assert_eq!(harness.rows(), saved);
    harness.step().await;
    assert_eq!(harness.rows(), saved);
    assert_eq!(harness.reads(), 2);
    assert_eq!(
        harness.sent(),
        [json!({ "room_id": "!chat:hs", "state_key": "", "enabled": true })]
    );
}

#[tokio::test]
async fn switches_are_sent_in_turn_and_one_not_sent_yet_is_taken_back() {
    let mut harness = Harness::open(vec![listed(
        vec![
            pack("!chat:hs", "a", Some("A"), false),
            pack("!chat:hs", "b", Some("B"), false),
        ],
        json!([]),
        false,
    )])
    .await;
    // A is in flight, so B waits, and A is switched back behind it.
    harness.key(KeyCode::Char(' ')).await;
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Char(' ')).await;
    harness.key(KeyCode::Up).await;
    harness.key(KeyCode::Char(' ')).await;
    assert!(harness.rows()[0].starts_with("> [ ] A"));
    assert!(harness.rows()[1].starts_with("  [x] B"));
    // B is taken back before it is sent.
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Char(' ')).await;
    assert_eq!(
        harness.rows()[1],
        "> [ ] B · 3 images · emoji and stickers · Chat"
    );

    for _ in 0..3 {
        harness.step().await;
    }
    let sent: Vec<(Value, Value)> = harness
        .sent()
        .into_iter()
        .map(|body| (body["state_key"].clone(), body["enabled"].clone()))
        .collect();
    assert_eq!(
        sent,
        [(json!("a"), json!(true)), (json!("a"), json!(false))]
    );
    assert_eq!(harness.reads(), 2, "one read after the last switch");
}

#[tokio::test]
async fn a_failed_switch_goes_back_and_says_why() {
    for (status, unsure) in [(403, false), (504, true), (0, true)] {
        let list = listed(
            vec![pack("!chat:hs", "", Some("Bears"), false)],
            json!([]),
            false,
        );
        let mut harness = Harness::open(vec![list]).await;
        harness.script.lock().unwrap().writes = [status].into();
        harness.key(KeyCode::Enter).await;
        harness.step().await;
        harness.step().await;
        let screen = harness.screen().replace('\n', " ");
        assert!(
            screen.contains("switching on Bears failed for @alice:example.com: "),
            "{screen}"
        );
        assert_eq!(
            screen.contains("it may still take effect"),
            unsure,
            "{screen}"
        );
        assert!(harness.rows()[0].starts_with("> [ ] Bears"));
    }
}

#[tokio::test]
async fn switches_that_fail_after_the_popup_closed_are_said_on_the_entry_line() {
    let list = listed(
        vec![
            pack("!chat:hs", "", Some("Bears"), true),
            pack("!chat:hs", "c", Some("Cats"), false),
        ],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![list]).await;
    harness.app.bootstrap = BootstrapStage::Done;
    harness.script.lock().unwrap().writes = [403, 403].into();
    harness.key(KeyCode::Enter).await;
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Enter).await;
    harness.key(KeyCode::Esc).await;
    assert_eq!(harness.app.mode, Mode::Compose);
    // The notices are about this account, whatever the filter is by then.
    let bob = Uuid::from_u128(2);
    harness.app.set_accounts(vec![
        account(ALICE, AccountState::Active),
        account_with_id(bob, "@bob:example.com", AccountState::Active),
    ]);
    harness.step().await;
    harness.step().await;
    let now = std::time::Instant::now();

    // Not over a prompt.
    harness.app.mode = Mode::LoginUsername;
    harness.app.poll_ended_sessions(now);
    assert!(!harness.app.status.text(false).contains("Bears"));
    harness.app.mode = Mode::Compose;
    harness.app.poll_ended_sessions(now);
    // What the prompt left on the line is shown for a moment first.
    harness
        .app
        .poll_ended_sessions(now + std::time::Duration::from_secs(60));
    assert!(harness
        .app
        .status
        .text(false)
        .starts_with("switching off Bears failed for @alice:example.com: "));
    // The other waits until that one could be read.
    harness
        .app
        .poll_ended_sessions(now + std::time::Duration::from_secs(60));
    assert!(harness.app.status.text(false).contains("Bears"));
    harness
        .app
        .poll_ended_sessions(now + std::time::Duration::from_secs(120));
    assert!(harness
        .app
        .status
        .text(false)
        .starts_with("switching on Cats failed for @alice:example.com: "));
}

#[tokio::test]
async fn each_failed_switch_is_said_until_the_next_change() {
    let list = listed(
        vec![
            pack("!chat:hs", "a", Some("A"), false),
            pack("!chat:hs", "b", Some("B"), false),
            pack("!chat:hs", "c", Some("C"), false),
        ],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![list]).await;
    harness.script.lock().unwrap().writes = [403, 403, 200].into();
    for _ in 0..3 {
        harness.key(KeyCode::Enter).await;
        harness.key(KeyCode::Down).await;
    }
    for _ in 0..4 {
        harness.step().await;
    }
    // C was saved after both, which does not make them old news.
    let screen = harness.screen();
    assert!(screen.contains("switching on A failed for "), "{screen}");
    assert!(screen.contains("switching on B failed for "), "{screen}");
    harness.key(KeyCode::Enter).await;
    assert!(!harness.screen().contains("failed"));
}

#[tokio::test]
async fn reopening_while_switches_are_saved_does_not_show_an_older_list() {
    let list = |a: bool| {
        listed(
            vec![
                pack("!chat:hs", "a", Some("A"), a),
                pack("!chat:hs", "b", Some("B"), false),
            ],
            json!([]),
            false,
        )
    };
    let mut harness = Harness::open(vec![list(false), list(false), list(true)]).await;
    harness.key(KeyCode::Enter).await;
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Enter).await;
    harness.key(KeyCode::Esc).await;
    harness.app.handle_command(parse("/packs")).await;
    // A is saved before the read that began first has answered.
    let (read, saved) = harness.read_and_write().await;
    harness.app.handle_bootstrap_outcome(saved).await;
    harness.app.handle_bootstrap_outcome(read).await;
    assert!(harness.rows().is_empty());
    assert!(harness.screen().contains("Loading packs…"));

    // B is still being saved when the next list arrives.
    let (read, saved) = harness.read_and_write().await;
    harness.app.handle_bootstrap_outcome(read).await;
    assert_eq!(
        harness.rows(),
        [
            "> [x] A · 3 images · emoji and stickers · Chat",
            "  [x] B · 3 images · emoji and stickers · Chat (saving…)",
        ]
    );
    harness.app.handle_bootstrap_outcome(saved).await;
}

#[tokio::test]
async fn a_read_from_before_a_reconnect_does_not_answer_for_the_server() {
    let list = listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![list]).await;
    harness.key(KeyCode::Char('r')).await;
    let old_read = harness.outcomes.recv().await.unwrap();
    harness.script.lock().unwrap().capabilities = None;
    harness.app.handle_live_frame(LiveFrame::Connected);
    harness.app.handle_bootstrap_outcome(old_read).await;
    harness.step().await;
    let screen = harness.screen().replace('\n', " ");
    assert!(
        screen.contains("this Axon server cannot manage them yet"),
        "{screen}"
    );
    assert_eq!(harness.reads(), 2);
}

#[tokio::test]
async fn an_unavailable_pack_can_be_switched_off_and_then_goes() {
    let gone = json!([{ "room_id": "!left:hs", "state_key": "k", "joined": false }]);
    let mut harness = Harness::open(vec![
        listed(Vec::new(), gone, false),
        listed(Vec::new(), json!([]), false),
    ])
    .await;
    harness.key(KeyCode::Enter).await;
    assert!(harness.rows()[0].starts_with("> [ ] !left:hs"));
    harness.step().await;
    assert!(harness.screen().contains("No packs yet."));
    assert_eq!(
        harness.sent(),
        [json!({ "room_id": "!left:hs", "state_key": "k", "enabled": false })]
    );
}

#[tokio::test]
async fn the_personal_pack_has_no_switch() {
    let personal = with(
        pack("", "", None, false),
        json!({ "room_id": null, "state_key": null }),
    );
    let mut harness = Harness::open(vec![listed(vec![personal], json!([]), false)]).await;
    harness.key(KeyCode::Enter).await;
    assert!(harness.screen().contains("Personal pack is always on"));
    assert!(harness.sent().is_empty());
}

#[tokio::test]
async fn an_older_server_is_named_and_not_asked_for_packs() {
    for capabilities in [None, Some(json!({ "edit_url_previews": true }))] {
        let mut harness = Harness::new(Vec::new()).await;
        harness.script.lock().unwrap().capabilities = capabilities;
        harness.app.handle_command(parse("/packs")).await;
        harness.step().await;
        let screen = harness.screen().replace('\n', " ");
        assert!(
            screen.contains("this Axon server cannot manage them yet"),
            "{screen}"
        );
        harness.key(KeyCode::Enter).await;
        assert_eq!((harness.reads(), harness.sent().len()), (0, 0));
    }
}

#[tokio::test]
async fn a_failed_read_keeps_the_list_and_r_retries() {
    let list = listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    );
    let error = (
        500,
        json!({ "error": { "code": "internal", "message": "broken" } }),
    );
    let mut harness = Harness::open(vec![error.clone(), list.clone(), error, list]).await;
    assert!(harness.screen().contains("Could not read the packs: "));
    assert!(harness.rows().is_empty());
    harness.key(KeyCode::Char('r')).await;
    harness.step().await;
    assert!(!harness.screen().contains("Could not read"));
    harness.key(KeyCode::Char('r')).await;
    harness.step().await;
    assert!(harness.screen().contains("Could not read the packs: "));
    assert_eq!(harness.rows().len(), 1);
}

fn details(account_id: Uuid, source: &str) -> LiveFrame {
    LiveFrame::RoomDetails {
        account_id,
        payload: serde_json::from_value(json!({ "room_id": "!x:hs", "sources": [source] }))
            .unwrap(),
    }
}

fn account_data(event_type: &str) -> LiveFrame {
    LiveFrame::AccountData {
        account_id: ACCOUNT,
        payload: serde_json::from_value(json!({ "event_type": event_type, "content": {} }))
            .unwrap(),
    }
}

#[tokio::test]
async fn frames_that_change_packs_read_the_open_list_again() {
    let list = listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![list]).await;
    let mut reads = 1;
    for frame in [
        details(ACCOUNT, "image_packs"),
        details(ACCOUNT, "space_graph"),
        account_data("m.image_pack.rooms"),
        account_data("im.ponies.emote_rooms"),
        account_data("im.ponies.user_emotes"),
        LiveFrame::Connected,
    ] {
        harness.app.handle_live_frame(frame);
        harness.step().await;
        reads += 1;
        assert_eq!(harness.reads(), reads);
    }
    for frame in [
        details(Uuid::from_u128(2), "image_packs"),
        details(ACCOUNT, "members"),
        account_data("m.direct"),
    ] {
        harness.app.handle_live_frame(frame);
    }
    harness.key(KeyCode::Esc).await;
    harness
        .app
        .handle_live_frame(details(ACCOUNT, "image_packs"));
    // Anything asked for above would finish before this.
    harness.app.handle_command(parse("/packs")).await;
    harness.step().await;
    assert_eq!(harness.reads(), reads + 1);
}

#[tokio::test]
async fn frames_during_a_read_ask_for_one_more() {
    let list = listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    );
    let mut harness = Harness::new(vec![list]).await;
    harness.app.handle_command(parse("/packs")).await;
    for _ in 0..3 {
        harness
            .app
            .handle_live_frame(details(ACCOUNT, "image_packs"));
    }
    harness.step().await;
    harness.step().await;
    assert_eq!(harness.reads(), 2);
    assert!(harness.outcomes.try_recv().is_err());
}

#[tokio::test]
async fn a_read_older_than_a_saved_switch_does_not_undo_it() {
    let off = listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    );
    let on = listed(
        vec![pack("!chat:hs", "", Some("Bears"), true)],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![off.clone(), off, on]).await;
    harness.key(KeyCode::Char('r')).await;
    let old_read = harness.outcomes.recv().await.unwrap();
    harness.key(KeyCode::Enter).await;
    harness.step().await;
    assert!(harness.rows()[0].starts_with("> [x] Bears"));
    harness.app.handle_bootstrap_outcome(old_read).await;
    assert!(harness.rows()[0].starts_with("> [x] Bears"));
    harness.step().await;
    assert!(harness.rows()[0].starts_with("> [x] Bears"));
    assert_eq!(harness.reads(), 3);
}

#[tokio::test]
async fn the_selection_follows_its_pack() {
    let a = || pack("!chat:hs", "a", Some("A"), false);
    let b = || pack("!chat:hs", "b", Some("B"), false);
    let c = || pack("!chat:hs", "c", Some("C"), false);
    let mut harness = Harness::open(vec![
        listed(vec![b(), c()], json!([]), false),
        listed(vec![a(), b(), c()], json!([]), false),
        listed(vec![a(), b()], json!([]), false),
    ])
    .await;
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Char('r')).await;
    harness.step().await;
    assert!(harness.rows()[2].starts_with("> [ ] C"));
    harness.key(KeyCode::Char('r')).await;
    harness.step().await;
    assert!(harness.rows()[1].starts_with("> [ ] B"));
}

#[tokio::test]
async fn several_accounts_need_a_choice() {
    let mut harness = Harness::new(Vec::new()).await;
    harness.app.set_accounts(vec![
        account(ALICE, AccountState::Active),
        account_with_id(Uuid::from_u128(2), "@bob:example.com", AccountState::Active),
    ]);
    harness.app.handle_command(parse("/packs")).await;
    assert_ne!(harness.app.mode, Mode::Popup(PopupKind::ImagePacks));
    assert!(harness.app.status.text(false).contains("/account"));
}

#[tokio::test]
async fn what_went_wrong_and_the_footer_are_in_view_in_a_long_list() {
    let packs = || {
        let name = |index| format!("Pack {index:02}");
        (0..30)
            .map(|index| pack("!chat:hs", &name(index), Some(&name(index)), false))
            .collect::<Vec<_>>()
    };
    let error = (
        500,
        json!({ "error": { "code": "internal", "message": "broken" } }),
    );
    let mut harness = Harness::open(vec![listed(packs(), json!([]), true), error]).await;
    for _ in 0..25 {
        harness.key(KeyCode::Down).await;
    }
    assert!(!harness.in_view(24).contains("Packs for"));
    harness.script.lock().unwrap().writes = [403].into();
    harness.key(KeyCode::Enter).await;
    harness.step().await;
    harness.step().await;
    let view = harness.in_view(24);
    assert!(view.contains("> [ ] Pack 25"), "{view}");
    assert!(view.contains("switching on Pack 25 failed for "), "{view}");
    assert!(view.contains("Could not read the packs: "), "{view}");

    assert!(!view.contains("There are more packs"), "{view}");
    for _ in 0..4 {
        harness.key(KeyCode::Down).await;
    }
    let view = harness.in_view(24);
    assert!(view.contains("> [ ] Pack 29"), "{view}");
    assert!(view.contains("There are more packs"), "{view}");
}

#[tokio::test]
async fn packs_that_look_alike_are_numbered() {
    let mut harness = Harness::open(vec![listed(
        vec![
            pack("!chat:hs", "key-b", None, false),
            with(
                pack("!chat:hs", "key-a", None, false),
                json!({ "image_count": 1 }),
            ),
            pack("!chat:hs", "c", Some("Cats"), false),
            pack("!art:hs", "c", Some("Cats"), false),
        ],
        json!([
            { "room_id": "!chat:hs", "state_key": "x", "joined": true },
            { "room_id": "!chat:hs", "state_key": "y", "joined": true },
        ]),
        false,
    )])
    .await;
    assert_eq!(
        harness.rows(),
        [
            "> [ ] Cats · 3 images · emoji and stickers · Art",
            "  [ ] Cats · 3 images · emoji and stickers · Chat",
            "  [ ] Chat (pack 1) · 1 image · emoji and stickers",
            "  [ ] Chat (pack 2) · 3 images · emoji and stickers",
            "  [x] Chat (pack 1) · deleted, or has not synced yet",
            "  [x] Chat (pack 2) · deleted, or has not synced yet",
        ]
    );
    harness.script.lock().unwrap().writes = [403].into();
    for _ in 0..3 {
        harness.key(KeyCode::Down).await;
    }
    harness.key(KeyCode::Enter).await;
    harness.step().await;
    assert_eq!(harness.sent()[0]["state_key"], "key-b");
    assert!(harness
        .screen()
        .contains("switching on Chat (pack 2) failed for "));
}

#[tokio::test]
async fn switches_of_another_account_do_not_hold_up_a_read() {
    let mut harness = Harness::new(vec![listed(
        vec![pack("!chat:hs", "", Some("Bears"), false)],
        json!([]),
        false,
    )])
    .await;
    harness.app.handle_command(parse("/packs")).await;
    let read = harness.outcomes.recv().await.unwrap();
    harness.app.image_packs.queue_for_test(Uuid::from_u128(2));
    harness
        .app
        .handle_bootstrap_outcome(BootstrapOutcome::ImagePacks(
            image_packs::ImagePacksOutcome::Written(Ok(())),
        ))
        .await;
    harness.app.handle_bootstrap_outcome(read).await;
    assert_eq!(harness.rows().len(), 1);
}

#[tokio::test]
async fn quitting_reports_the_switches_it_leaves_unsaved() {
    let list = listed(
        vec![
            pack("!chat:hs", "a", Some("A"), false),
            pack("!chat:hs", "b", Some("B"), true),
        ],
        json!([]),
        false,
    );
    let mut harness = Harness::open(vec![list]).await;
    assert_eq!(harness.app.unsaved_image_packs_report(), None);
    harness.key(KeyCode::Enter).await;
    harness.key(KeyCode::Down).await;
    harness.key(KeyCode::Enter).await;
    harness.app.handle_command(parse("/quit")).await;
    assert!(harness.app.should_quit);
    assert_eq!(
        harness.app.unsaved_image_packs_report().as_deref(),
        Some(
            "axon-tui quit before these image pack switches were saved:\n  \
             switching on A for @alice:example.com (may still be saved)\n  \
             switching off B for @alice:example.com"
        )
    );
}
