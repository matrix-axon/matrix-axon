//! Image-pack writes against a stand-in homeserver that keeps state and account
//! data, and can be told to fail (ADR 0156 sections 2, 5 and 6).

use std::collections::BTreeMap;

use axon_core::image_pack::edit::{NewImage, NewPack, PackEdit, PackError, WrittenPack};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use super::disowned_room_tests::{gateway_for, serve};
use super::*;

const ME: &str = "@leaver:localhost";
const ROOM: &str = "!packs:localhost";
const STABLE: &str = "m.room.image_pack";
const LEGACY: &str = "im.ponies.room_emotes";
const ENABLED: &str = "m.image_pack.rooms";
const LEGACY_ENABLED: &str = "im.ponies.emote_rooms";

#[derive(Default)]
struct Hs {
    /// Room, type and state key.
    state: BTreeMap<(String, String, String), Value>,
    /// Room to user to membership.
    members: BTreeMap<String, BTreeMap<String, String>>,
    account_data: BTreeMap<String, Value>,
    /// The bodies of `createRoom`, in order.
    created: Vec<Value>,
    /// Every write, as `state <type>`, `data <type>` or `create`.
    writes: Vec<String>,
    /// Requests to refuse, named as in `writes`, or `members`.
    fail: BTreeMap<String, (StatusCode, &'static str)>,
    /// Create the room, and then fail the request as `fail` says.
    lose_create_response: bool,
}

type Shared = Arc<Mutex<Hs>>;

fn error(status: StatusCode, errcode: &str) -> Response {
    (status, Json(json!({ "errcode": errcode, "error": "no" }))).into_response()
}

fn refusal(hs: &Hs, what: &str) -> Option<Response> {
    hs.fail
        .get(what)
        .map(|(status, errcode)| error(*status, errcode))
}

/// Reads answer a moment late, so that overlapping edits would read the same
/// content.
async fn slow(response: Response) -> Response {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    response
}

async fn get_state(hs: Shared, room: String, kind: String, key: String) -> Response {
    let found = hs.lock().unwrap().state.get(&(room, kind, key)).cloned();
    slow(match found {
        Some(content) => Json(content).into_response(),
        None => error(StatusCode::NOT_FOUND, "M_NOT_FOUND"),
    })
    .await
}

fn put_state(hs: Shared, room: String, kind: String, key: String, body: Value) -> Response {
    let mut hs = hs.lock().unwrap();
    let what = format!("state {kind}");
    if let Some(refused) = refusal(&hs, &what) {
        return refused;
    }
    hs.writes.push(what);
    let id = format!("$write{}", hs.writes.len());
    hs.state.insert((room, kind, key), body);
    Json(json!({ "event_id": id })).into_response()
}

async fn members(State(hs): State<Shared>, Path(room): Path<String>) -> Response {
    let hs = hs.lock().unwrap();
    if let Some(refused) = refusal(&hs, "members") {
        return refused;
    }
    let Some(members) = hs.members.get(&room) else {
        return error(StatusCode::FORBIDDEN, "M_FORBIDDEN");
    };
    let chunk: Vec<Value> = members
        .iter()
        .map(|(user, membership)| {
            json!({
                "type": "m.room.member", "state_key": user, "sender": user,
                "event_id": format!("$member-{user}"), "room_id": room,
                "origin_server_ts": 1, "content": { "membership": membership },
            })
        })
        .collect();
    Json(json!({ "chunk": chunk })).into_response()
}

async fn create_room(State(hs): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut hs = hs.lock().unwrap();
    let refused = refusal(&hs, "create");
    if let (Some(refused), false) = (&refused, hs.lose_create_response) {
        return error(refused.status(), "M_UNKNOWN");
    }
    hs.writes.push("create".to_owned());
    hs.created.push(body.clone());
    let room = format!("!own{}:localhost", hs.created.len());
    hs.own_room(&room);
    for event in body["initial_state"].as_array().unwrap() {
        let text = |field: &str| event[field].as_str().unwrap().to_owned();
        hs.state.insert(
            (room.clone(), text("type"), text("state_key")),
            event["content"].clone(),
        );
    }
    refused.unwrap_or_else(|| Json(json!({ "room_id": room })).into_response())
}

async fn get_data(State(hs): State<Shared>, Path((_, kind)): Path<(String, String)>) -> Response {
    let (refused, found) = {
        let hs = hs.lock().unwrap();
        (
            refusal(&hs, &format!("read {kind}")),
            hs.account_data.get(&kind).cloned(),
        )
    };
    slow(match (refused, found) {
        (Some(refused), _) => refused,
        (None, Some(content)) => Json(content).into_response(),
        (None, None) => error(StatusCode::NOT_FOUND, "M_NOT_FOUND"),
    })
    .await
}

async fn put_data(
    State(hs): State<Shared>,
    Path((_, kind)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let mut hs = hs.lock().unwrap();
    let what = format!("data {kind}");
    if let Some(refused) = refusal(&hs, &what) {
        return refused;
    }
    hs.writes.push(what);
    hs.account_data.insert(kind, body);
    Json(json!({})).into_response()
}

fn homeserver(hs: Shared) -> Router {
    type Params = Query<BTreeMap<String, String>>;
    let keyed = get(
        |State(hs): State<Shared>,
         Path((room, kind, key)): Path<(String, String, String)>,
         _: Params| { get_state(hs, room, kind, key) },
    )
    .put(
        |State(hs): State<Shared>,
         Path((room, kind, key)): Path<(String, String, String)>,
         Json(body): Json<Value>| async move { put_state(hs, room, kind, key, body) },
    );
    let unkeyed = || {
        get(
            |State(hs): State<Shared>, Path((room, kind)): Path<(String, String)>| {
                get_state(hs, room, kind, String::new())
            },
        )
        .put(
            |State(hs): State<Shared>,
             Path((room, kind)): Path<(String, String)>,
             Json(body): Json<Value>| async move {
                put_state(hs, room, kind, String::new(), body)
            },
        )
    };
    let v3 = "/_matrix/client/v3";
    Router::new()
        .route(
            &format!("{v3}/rooms/{{room}}/state/{{kind}}/{{key}}"),
            keyed,
        )
        .route(&format!("{v3}/rooms/{{room}}/state/{{kind}}/"), unkeyed())
        .route(&format!("{v3}/rooms/{{room}}/state/{{kind}}"), unkeyed())
        .route(&format!("{v3}/rooms/{{room}}/members"), get(members))
        .route(&format!("{v3}/createRoom"), post(create_room))
        .route(
            &format!("{v3}/user/{{user}}/account_data/{{kind}}"),
            get(get_data).put(put_data),
        )
        .with_state(hs)
}

impl Hs {
    /// A room only the account is in, that nobody can join uninvited.
    fn own_room(&mut self, room: &str) {
        self.members.insert(
            room.to_owned(),
            BTreeMap::from([(ME.to_owned(), "join".to_owned())]),
        );
        self.join_rule(room, "invite");
    }

    fn join_rule(&mut self, room: &str, rule: &str) {
        self.put(room, "m.room.join_rules", "", json!({ "join_rule": rule }));
    }

    fn member(&mut self, room: &str, user: &str, membership: &str) {
        self.members
            .get_mut(room)
            .unwrap()
            .insert(user.to_owned(), membership.to_owned());
    }

    fn put(&mut self, room: &str, kind: &str, key: &str, content: Value) {
        self.state
            .insert((room.to_owned(), kind.to_owned(), key.to_owned()), content);
    }

    fn pack(&self, room: &str, kind: &str, key: &str) -> Option<Value> {
        self.state
            .get(&(room.to_owned(), kind.to_owned(), key.to_owned()))
            .cloned()
    }
}

struct Fixture {
    gateway: SdkGateway,
    store: Store,
    account: Uuid,
    hs: Shared,
    live: broadcast::Receiver<LiveFrame>,
}

impl Fixture {
    async fn new() -> Self {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        let account = store
            .upsert_account(
                &format!("@packs-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account")
            .account_id;
        let hs = Shared::default();
        let addr = serve(homeserver(hs.clone())).await;
        let (_, manager) = gateway_for(addr, account).await;
        let (live_tx, live) = broadcast::channel(64);
        Self {
            gateway: SdkGateway::new(manager, store.clone(), live_tx),
            store,
            account,
            hs,
            live,
        }
    }

    fn hs(&self) -> std::sync::MutexGuard<'_, Hs> {
        self.hs.lock().unwrap()
    }

    fn writes(&self) -> Vec<String> {
        std::mem::take(&mut self.hs().writes)
    }

    async fn create_own(&self, key: &str) -> Result<WrittenPack, GatewayError> {
        self.gateway
            .create_image_pack(self.account, &new_pack(None, key, false))
            .await
    }

    async fn edit(&self, key: &str, edit: PackEdit) -> Result<WrittenPack, GatewayError> {
        self.gateway
            .edit_image_pack(self.account, ROOM, key, &edit)
            .await
    }

    async fn enable(&self, room: &str, key: &str, on: bool) -> Result<(), GatewayError> {
        self.gateway
            .set_image_pack_enabled(self.account, room, key, on)
            .await
    }

    async fn local(&self, kind: &str) -> Option<Value> {
        self.store
            .account_data(self.account, None, kind)
            .await
            .expect("read")
            .map(|row| row.content)
    }

    async fn stored_room(&self) -> Vec<String> {
        self.store
            .own_image_pack_room_candidates(self.account)
            .await
            .expect("read")
    }
}

fn image(shortcode: &str) -> NewImage {
    NewImage {
        shortcode: shortcode.to_owned(),
        url: format!("mxc://localhost/{shortcode}"),
        body: None,
        info: None,
    }
}

fn adding(shortcode: &str) -> PackEdit {
    PackEdit {
        set: vec![image(shortcode)],
        ..PackEdit::default()
    }
}

fn new_pack(room: Option<&str>, key: &str, enable: bool) -> NewPack {
    NewPack {
        room_id: room.map(str::to_owned),
        state_key: key.to_owned(),
        edit: PackEdit {
            display_name: Some(Some(format!("Pack {key}"))),
            ..adding("wave")
        },
        enable,
    }
}

fn existing() -> Value {
    json!({
        "pack": { "display_name": "Cats", "org.example.extra": 1 },
        "images": { "cat": { "url": "mxc://localhost/cat", "org.example.more": [2] } },
        "org.example.top": true,
    })
}

/// Two people adding images at once, whom nothing but the lock keeps apart.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_edits_both_survive_and_unknown_fields_are_kept() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, STABLE, "", existing());
    let (a, b) = tokio::join!(f.edit("", adding("dog")), f.edit("", adding("fox")));
    a.unwrap();
    b.unwrap();
    let pack = f.hs().pack(ROOM, STABLE, "").unwrap();
    for name in ["cat", "dog", "fox"] {
        assert!(pack["images"][name].is_object(), "{name} is in {pack}");
    }
    assert_eq!(pack["images"]["cat"], existing()["images"]["cat"]);
    assert_eq!(pack["pack"], existing()["pack"]);
    assert_eq!(pack["org.example.top"], true);
    assert_eq!(f.writes(), ["state m.room.image_pack"; 2]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_pack_is_edited_in_the_forms_it_has() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, LEGACY, "old", existing());
    let edited = f.edit("old", adding("dog")).await.unwrap();
    assert_eq!(edited.event_type, LEGACY);
    assert_eq!(f.writes(), ["state im.ponies.room_emotes"]);
    assert!(f.hs().pack(ROOM, STABLE, "old").is_none());

    f.hs().put(ROOM, STABLE, "both", existing());
    f.hs().put(ROOM, LEGACY, "both", json!({ "images": {} }));
    let edited = f.edit("both", adding("dog")).await.unwrap();
    assert_eq!(edited.event_type, STABLE);
    assert_eq!(
        f.hs().pack(ROOM, STABLE, "both"),
        Some(edited.content.clone())
    );
    assert_eq!(f.hs().pack(ROOM, LEGACY, "both"), Some(edited.content));
    f.writes();

    // Saving the same thing again writes nothing.
    assert_eq!(f.edit("both", adding("dog")).await.unwrap().event_id, None);
    assert!(f.writes().is_empty());

    // The legacy copy is a courtesy to other clients, not part of the result.
    f.hs().fail.insert(
        format!("state {LEGACY}"),
        (StatusCode::FORBIDDEN, "M_FORBIDDEN"),
    );
    f.edit("both", adding("fox")).await.unwrap();
    assert!(f.hs().pack(ROOM, STABLE, "both").unwrap()["images"]["fox"].is_object());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_missing_or_cleared_pack_is_not_found_and_not_brought_back() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, STABLE, "cleared", json!({}));
    // Readers let the cleared stable pack hide this one.
    f.hs().put(ROOM, LEGACY, "cleared", existing());
    for key in ["cleared", "absent"] {
        let err = f.edit(key, adding("dog")).await.unwrap_err();
        assert!(matches!(err, GatewayError::ImagePackNotFound(_)), "{err:?}");
    }
    assert!(f.writes().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_edit_writes_nothing() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, STABLE, "", existing());
    let mut other_cat = adding("cat");
    other_cat.set[0].url = "mxc://localhost/other".to_owned();
    let err = f.edit("", other_cat).await.unwrap_err();
    assert!(
        matches!(&err, GatewayError::ImagePack(PackError::ShortcodesTaken(names)) if names == &["cat"]),
        "{err:?}"
    );
    assert!(f.writes().is_empty());
    f.hs().fail.insert(
        format!("state {STABLE}"),
        (StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE"),
    );
    let err = f.edit("", adding("dog")).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::ImagePack(PackError::TooLarge(_))),
        "{err:?}"
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retried_create_returns_the_first_pack_and_finishes_enabling_it() {
    let f = Fixture::new().await;
    let pack = new_pack(Some(ROOM), "key", true);
    f.hs().fail.insert(
        format!("data {ENABLED}"),
        (StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN"),
    );
    f.gateway
        .create_image_pack(f.account, &pack)
        .await
        .unwrap_err();
    assert_eq!(f.writes(), ["state m.room.image_pack"]);

    f.hs().fail.clear();
    // Someone edited it in between; the retry must not undo that.
    f.edit("key", adding("dog")).await.unwrap();
    f.writes();
    let retried = f.gateway.create_image_pack(f.account, &pack).await.unwrap();
    assert!(retried.content["images"]["dog"].is_object());
    assert_eq!(
        f.writes(),
        ["data m.image_pack.rooms", "data im.ponies.emote_rooms"]
    );
    assert_eq!(
        f.local(ENABLED).await,
        Some(json!({ "rooms": { ROOM: { "key": {} } } }))
    );
}

/// The second pack comes before the room has synced, and even before the first
/// response.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn own_packs_share_one_private_room() {
    let f = Fixture::new().await;
    let (a, b) = tokio::join!(f.create_own("a"), f.create_own("b"));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.room_id, b.room_id);
    assert_eq!(f.stored_room().await, std::slice::from_ref(&a.room_id));
    {
        let hs = f.hs();
        let [created] = hs.created.as_slice() else {
            panic!("one room, not {:?}", hs.created);
        };
        assert_eq!(created["creation_content"]["type"], "com.beeper.image_pack");
        assert_eq!(created["preset"], "private_chat");
        assert_eq!(
            created["power_level_content_override"]["events_default"],
            100
        );
        assert_eq!(created["initial_state"][0]["type"], STABLE);
        assert_eq!(created["initial_state"].as_array().unwrap().len(), 1);
    }
    let enabled = json!({ "rooms": { a.room_id.as_str(): { "a": {}, "b": {} } } });
    assert_eq!(f.local(ENABLED).await, Some(enabled));
    f.writes();

    assert_eq!(f.create_own("a").await.unwrap().room_id, a.room_id);
    assert!(f.writes().is_empty(), "nothing is left for a retry to do");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_shared_or_departed_room_takes_no_more_of_the_users_own_packs() {
    type Change = fn(&mut Hs, &str);
    let changes: [(&str, Change); 5] = [
        ("joined", |hs, room| {
            hs.member(room, "@bob:localhost", "join")
        }),
        ("invited", |hs, room| {
            hs.member(room, "@bob:localhost", "invite")
        }),
        ("public", |hs, room| hs.join_rule(room, "public")),
        ("left", |hs, room| hs.member(room, ME, "leave")),
        ("forgotten", |hs, room| {
            hs.members.remove(room);
        }),
    ];
    for (what, change) in changes {
        let f = Fixture::new().await;
        let first = f.create_own("a").await.unwrap();
        change(&mut f.hs(), &first.room_id);
        // A departed room still answers for the pack, and must not be believed.
        let departed = matches!(what, "left" | "forgotten");
        let again = f.create_own("a").await.unwrap();
        assert_eq!(again.room_id != first.room_id, departed, "{what}: retry");
        let second = f.create_own("b").await.unwrap();
        assert_ne!(second.room_id, first.room_id, "{what}: next pack");
        assert_eq!(f.hs().created.len(), 2, "{what}");
        assert_eq!(f.stored_room().await, [second.room_id], "{what}");
    }
}

/// Someone who has left, or was banned, does not make the room shared.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn former_members_do_not_rule_a_room_out() {
    let f = Fixture::new().await;
    let first = f.create_own("a").await.unwrap();
    f.hs().member(&first.room_id, "@bob:localhost", "leave");
    f.hs().member(&first.room_id, "@eve:localhost", "ban");
    assert_eq!(f.create_own("b").await.unwrap().room_id, first.room_id);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unsettled_room_fails_the_create_and_never_makes_another() {
    let f = Fixture::new().await;
    f.create_own("a").await.unwrap();
    f.writes();
    f.hs().fail.insert(
        "members".to_owned(),
        (StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN"),
    );
    f.create_own("b").await.unwrap_err();
    assert!(f.writes().is_empty());
    f.hs().fail.clear();
    f.create_own("b").await.unwrap();
    assert_eq!(f.hs().created.len(), 1);
}

/// The homeserver replaced a shared room, and its answer was lost. The stored
/// room is still the shared one, so once the new room syncs the retry has to
/// look past it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_lost_create_response_is_found_once_the_room_has_synced() {
    let f = Fixture::new().await;
    let shared = f.create_own("a").await.unwrap().room_id;
    {
        let mut hs = f.hs();
        hs.member(&shared, "@bob:localhost", "join");
        hs.lose_create_response = true;
        hs.fail
            .insert("create".to_owned(), (StatusCode::BAD_GATEWAY, "M_UNKNOWN"));
    }
    f.create_own("b").await.unwrap_err();
    assert_eq!(f.stored_room().await, [shared]);
    f.hs().fail.clear();
    f.hs().lose_create_response = false;

    let replacement = "!own2:localhost";
    let me = f
        .store
        .get_account(f.account)
        .await
        .unwrap()
        .unwrap()
        .user_id;
    for (kind, key, content) in [
        (
            "m.room.create",
            "",
            json!({ "type": "com.beeper.image_pack" }),
        ),
        (
            "m.room.member",
            me.as_str(),
            json!({ "membership": "join" }),
        ),
    ] {
        f.store
            .upsert_room_state(&axon_store::RoomStateUpsert {
                account_id: f.account,
                room_id: replacement,
                event_type: kind,
                state_key: key,
                event_id: &format!("${}", Uuid::new_v4()),
                sender: &me,
                origin_ts: 1,
                content: Some(content),
            })
            .await
            .unwrap();
    }
    let retried = f.create_own("b").await.unwrap();
    assert_eq!(retried.room_id, replacement);
    assert_eq!(f.hs().created.len(), 2, "no third room");
    let enabled = f.local(ENABLED).await.unwrap();
    assert!(enabled["rooms"][replacement]["b"].is_object(), "{enabled}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enabling_changes_each_list_on_its_own_and_is_readable_at_once() {
    let mut f = Fixture::new().await;
    let other = json!({ "order": 3 });
    let legacy = json!({ "rooms": { "!x:localhost": { "k": other } }, "extra": 1 });
    f.hs()
        .account_data
        .insert(LEGACY_ENABLED.to_owned(), legacy.clone());
    let (a, b) = tokio::join!(f.enable(ROOM, "", true), f.enable(ROOM, "b", true));
    a.unwrap();
    b.unwrap();
    let both = json!({
        "rooms": { "!x:localhost": { "k": other }, ROOM: { "": {}, "b": {} } },
        "extra": 1,
    });
    for kind in [ENABLED, LEGACY_ENABLED] {
        assert_eq!(f.hs().account_data[kind], both, "{kind}");
        assert_eq!(f.local(kind).await, Some(both.clone()), "{kind}");
    }
    let LiveFrame::AccountDataChanged(frame) = f.live.try_recv().expect("a frame") else {
        panic!("expected account_data.changed");
    };
    assert_eq!(frame.event_type, ENABLED);

    // From here the stable list decides, and the legacy one keeps what only it
    // has.
    f.hs()
        .account_data
        .insert(ENABLED.to_owned(), json!({ "rooms": { ROOM: { "": {} } } }));
    f.writes();
    f.enable(ROOM, "", false).await.unwrap();
    assert!(f.hs().account_data[ENABLED]["rooms"][ROOM]
        .get("")
        .is_none());
    assert!(f.hs().account_data[LEGACY_ENABLED]["rooms"][ROOM]["b"].is_object());
    f.writes();
    f.enable(ROOM, "", false).await.unwrap();
    assert!(f.writes().is_empty(), "already disabled");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_the_stable_list_decides_whether_enabling_worked() {
    let f = Fixture::new().await;
    f.hs()
        .account_data
        .insert(ENABLED.to_owned(), json!({ "rooms": {} }));
    let down = (StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN");
    for what in [
        format!("data {LEGACY_ENABLED}"),
        format!("read {LEGACY_ENABLED}"),
    ] {
        f.hs().fail = BTreeMap::from([(what.clone(), down)]);
        f.enable(ROOM, &what, true).await.unwrap();
        assert!(f.local(ENABLED).await.unwrap()["rooms"][ROOM][&what].is_object());
    }
    // With no stable list, an unread legacy one may hold packs that a new
    // stable list would switch off.
    f.hs().account_data.clear();
    f.writes();
    f.enable(ROOM, "k", true).await.unwrap_err();
    f.hs().fail = BTreeMap::from([(format!("data {ENABLED}"), down)]);
    f.enable(ROOM, "k", true).await.unwrap_err();
    assert!(f.writes().is_empty());
}

/// Axon's copy can be behind a homeserver that already has the change: an
/// earlier try timed out after its write.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_retried_enable_brings_the_local_copy_up_to_date() {
    let f = Fixture::new().await;
    let on = json!({ "rooms": { ROOM: { "k": {} } } });
    for kind in [ENABLED, LEGACY_ENABLED] {
        f.hs().account_data.insert(kind.to_owned(), on.clone());
    }
    f.enable(ROOM, "k", true).await.unwrap();
    assert!(f.writes().is_empty());
    assert_eq!(f.local(ENABLED).await, Some(on));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn deleting_disables_first_and_can_be_repeated() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, STABLE, "k", existing());
    f.hs().put(ROOM, LEGACY, "k", existing());
    f.enable(ROOM, "k", true).await.unwrap();
    f.writes();
    f.hs().fail.insert(
        format!("state {STABLE}"),
        (StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN"),
    );
    let delete = || f.gateway.delete_image_pack(f.account, ROOM, "k");
    delete().await.unwrap_err();
    assert_eq!(
        f.writes(),
        [
            "data m.image_pack.rooms",
            "data im.ponies.emote_rooms",
            "state im.ponies.room_emotes"
        ]
    );
    f.hs().fail.clear();
    delete().await.unwrap();
    assert_eq!(f.hs().pack(ROOM, STABLE, "k"), Some(json!({})));
    assert_eq!(f.hs().pack(ROOM, LEGACY, "k"), Some(json!({})));
    f.writes();
    delete().await.unwrap();
    assert!(f.writes().is_empty());
    let err = f
        .gateway
        .delete_image_pack(f.account, ROOM, "absent")
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::ImagePackNotFound(_)), "{err:?}");
}

/// Other clients still show a legacy copy that stays, and a cleared stable pack
/// would hide it here, where nobody could delete it again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_legacy_copy_that_stays_fails_the_delete_and_keeps_the_pack() {
    let f = Fixture::new().await;
    f.hs().put(ROOM, STABLE, "k", existing());
    f.hs().put(ROOM, LEGACY, "k", existing());
    f.hs().fail.insert(
        format!("state {LEGACY}"),
        (StatusCode::FORBIDDEN, "M_FORBIDDEN"),
    );
    let delete = || f.gateway.delete_image_pack(f.account, ROOM, "k");
    let err = delete().await.unwrap_err();
    assert!(matches!(err, GatewayError::Forbidden(_)), "{err:?}");
    for kind in [STABLE, LEGACY] {
        assert_eq!(f.hs().pack(ROOM, kind, "k"), Some(existing()), "{kind}");
    }
    f.hs().fail.clear();
    delete().await.unwrap();
    for kind in [STABLE, LEGACY] {
        assert_eq!(f.hs().pack(ROOM, kind, "k"), Some(json!({})), "{kind}");
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_full_enabled_list_refuses_a_new_pack_before_it_is_written() {
    let f = Fixture::new().await;
    let packs = |count: usize| -> Value {
        let packs: serde_json::Map<_, _> = (0..count).map(|n| (n.to_string(), json!({}))).collect();
        json!({ "rooms": { ROOM: packs } })
    };
    let fill = |kind: &str, count| {
        f.hs().account_data.insert(kind.to_owned(), packs(count));
    };
    // The legacy list counts when it is the only one.
    fill(LEGACY_ENABLED, 256);
    let in_room = new_pack(Some(ROOM), "new", true);
    for _ in 0..2 {
        for err in [
            f.create_own("a").await.unwrap_err(),
            f.gateway
                .create_image_pack(f.account, &in_room)
                .await
                .unwrap_err(),
        ] {
            assert!(matches!(err, GatewayError::Invalid(_)), "{err:?}");
        }
        assert!(f.writes().is_empty());
        fill(ENABLED, 256);
    }
    // One that is not to be enabled needs no place.
    f.gateway
        .create_image_pack(f.account, &new_pack(Some(ROOM), "off", false))
        .await
        .unwrap();

    // Two at once, and one place.
    fill(ENABLED, 255);
    let (a, b) = tokio::join!(f.create_own("a"), f.create_own("b"));
    assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
    let (made, refused) = if a.is_ok() { ("a", "b") } else { ("b", "a") };
    let room = a.or(b).unwrap().room_id;
    assert!(f.hs().pack(&room, STABLE, refused).is_none());
    // Its retry finds it in the full list.
    assert_eq!(f.create_own(made).await.unwrap().room_id, room);
}

/// Packs in different rooms, and a switch, share the same places.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn whatever_enables_a_pack_waits_its_turn_for_the_last_place() {
    let f = Fixture::new().await;
    let packs: serde_json::Map<_, _> = (0..255).map(|n| (n.to_string(), json!({}))).collect();
    let list = json!({ "rooms": { ROOM: packs } });
    f.hs().put(ROOM, STABLE, "there", existing());
    for round in 0..5 {
        f.hs().account_data.insert(ENABLED.to_owned(), list.clone());
        let keys = [format!("a{round}"), format!("b{round}")];
        let [a, b] = keys.each_ref().map(|key| new_pack(Some(ROOM), key, true));
        let (a, b, switch) = tokio::join!(
            f.gateway.create_image_pack(f.account, &a),
            f.gateway.create_image_pack(f.account, &b),
            f.gateway
                .set_image_pack_enabled(f.account, ROOM, "there", true),
        );
        let done = [a.is_ok(), b.is_ok(), switch.is_ok()];
        assert_eq!(done.iter().filter(|ok| **ok).count(), 1, "{done:?}");
        for (key, ok) in keys.iter().zip(done) {
            assert_eq!(f.hs().pack(ROOM, STABLE, key).is_some(), ok, "{key}");
        }
    }
}

#[tokio::test]
async fn a_keyed_lock_lasts_only_while_it_is_used() {
    let locks = KeyedLocks::default();
    let held = locks.lock(0).await;
    let waiting = tokio::spawn({
        let locks = locks.clone();
        async move { locks.lock(0).await }
    });
    tokio::task::yield_now().await;
    for key in 1..100 {
        drop(locks.lock(key).await);
    }
    assert!(locks.0.lock().unwrap().len() <= 2);
    assert!(!waiting.is_finished(), "0 is still locked");
    drop(held);
    drop(waiting.await.unwrap());
}
