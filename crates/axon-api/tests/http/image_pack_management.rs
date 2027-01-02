//! The routes that manage image packs (ADR 0156 section 5), over a stub port.

use std::collections::HashMap;

use axon_api::{ImagePackSender, SendError};
use axon_core::image_pack::edit::{
    NewPack, PackEdit, PackError, PackPermissions, PackUpload, WrittenPack,
};
use axon_core::image_pack::PackUsage;
use common::StubUploads;

use super::*;

const ROOM: &str = "!packs:localhost";

/// Records each write, and answers with what it was told to.
#[derive(Default)]
struct StubPacks {
    calls: Mutex<Vec<String>>,
    created: Mutex<Vec<NewPack>>,
    edits: Mutex<Vec<PackEdit>>,
    fail: Mutex<Option<SendError>>,
    permissions: HashMap<String, PackPermissions>,
    /// Held up until notified, when set.
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl StubPacks {
    async fn answer(&self, call: String) -> Result<(), SendError> {
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.calls.lock().unwrap().push(call);
        self.fail.lock().unwrap().take().map_or(Ok(()), Err)
    }

    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

fn written(room_id: &str, state_key: &str) -> WrittenPack {
    WrittenPack {
        room_id: room_id.to_owned(),
        event_type: "m.room.image_pack".to_owned(),
        state_key: state_key.to_owned(),
        event_id: Some("$written".to_owned()),
        content: json!({
            "pack": { "display_name": "Cats", "usage": ["sticker"] },
            "images": {
                " cat ": { "url": "mxc://localhost/cat" },
                "bad": { "url": "https://example.org/no" },
            },
        }),
    }
}

#[async_trait]
impl ImagePackSender for StubPacks {
    async fn create(&self, _: Uuid, pack: NewPack) -> Result<WrittenPack, SendError> {
        let room = pack.room_id.clone().unwrap_or("!own:localhost".to_owned());
        let result = written(&room, &pack.state_key);
        self.created.lock().unwrap().push(pack);
        self.answer(format!("create {room}")).await?;
        Ok(result)
    }

    async fn edit(
        &self,
        _: Uuid,
        room_id: &str,
        state_key: &str,
        edit: PackEdit,
    ) -> Result<WrittenPack, SendError> {
        self.edits.lock().unwrap().push(edit);
        self.answer(format!("edit {room_id} '{state_key}'")).await?;
        Ok(written(room_id, state_key))
    }

    async fn delete(&self, _: Uuid, room_id: &str, state_key: &str) -> Result<(), SendError> {
        self.answer(format!("delete {room_id} '{state_key}'")).await
    }

    async fn set_enabled(
        &self,
        _: Uuid,
        room_id: &str,
        state_key: &str,
        enabled: bool,
    ) -> Result<(), SendError> {
        self.answer(format!("enable {room_id} '{state_key}' {enabled}"))
            .await
    }

    async fn upload_image(&self, _: Uuid, image: PackUpload) -> Result<String, SendError> {
        self.answer(format!("upload {}", image.mimetype)).await?;
        Ok("mxc://localhost/uploaded".to_owned())
    }

    async fn permissions(&self, _: Uuid, room_ids: &[String]) -> HashMap<String, PackPermissions> {
        self.permissions
            .iter()
            .filter(|(room, _)| room_ids.contains(room))
            .map(|(room, allowed)| (room.clone(), *allowed))
            .collect()
    }
}

struct Fixture {
    app: axum::Router,
    store: Store,
    account: Uuid,
    me: String,
    packs: Arc<StubPacks>,
    uploads: Arc<StubUploads>,
}

impl Fixture {
    async fn new(packs: StubPacks) -> Self {
        let store = store().await;
        let me = format!("@manage-{}:localhost", Uuid::new_v4());
        let account = store
            .upsert_account(&me, "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        let packs = Arc::new(packs);
        let uploads = Arc::new(StubUploads::ok());
        let (live, _) = tokio::sync::broadcast::channel(16);
        let app = axon_api::router(
            AppState::new(
                store.clone(),
                live,
                Arc::new(StubSender::ok("$unused")),
                Arc::new(StubLifecycle::ok(account)),
                Arc::new(StubVerification::ok("$unused")),
                Arc::new(StubTrust::ok()),
                Arc::new(StubDeviceList::ok()),
                Arc::new(StubTokenVerifier::ok()),
                Arc::new(StubMediaProxy),
                None,
            )
            .with_image_packs(packs.clone())
            .with_staged_uploads(uploads.clone()),
        );
        Self {
            app,
            store,
            account,
            me,
            packs,
            uploads,
        }
    }

    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let uri = format!("/v1/accounts/{}{path}", self.account);
        request(&self.app, method, &uri, body, Some(&bearer())).await
    }

    async fn state(&self, room: &str, kind: &str, key: &str, content: Value) {
        self.store
            .upsert_room_state(&RoomStateUpsert {
                account_id: self.account,
                room_id: room,
                event_type: kind,
                state_key: key,
                event_id: &format!("${}", Uuid::new_v4()),
                sender: &self.me,
                origin_ts: 1,
                content: Some(content),
            })
            .await
            .unwrap();
    }

    async fn join(&self, room: &str) {
        self.state(
            room,
            "m.room.member",
            &self.me,
            json!({ "membership": "join" }),
        )
        .await;
    }
}

fn pack(names: &[&str]) -> Value {
    let images: serde_json::Map<_, _> = names
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                json!({ "url": "mxc://localhost/image" }),
            )
        })
        .collect();
    json!({ "images": images })
}

/// Permission is needed for every form an edit would write.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn lists_say_what_the_account_may_do() {
    let room = |name: &str| format!("!{name}:localhost");
    let f = Fixture::new(StubPacks {
        permissions: HashMap::from([
            (
                room("stable-only"),
                PackPermissions {
                    stable: true,
                    legacy: false,
                },
            ),
            (
                room("legacy-only"),
                PackPermissions {
                    stable: false,
                    legacy: true,
                },
            ),
        ]),
        ..StubPacks::default()
    })
    .await;
    for name in ["stable-only", "legacy-only", "unknown"] {
        f.join(&room(name)).await;
        f.state(&room(name), "m.room.image_pack", "s", pack(&["a"]))
            .await;
        f.state(&room(name), "im.ponies.room_emotes", "l", pack(&["a"]))
            .await;
        f.state(&room(name), "m.room.image_pack", "both", pack(&["a"]))
            .await;
        f.state(&room(name), "im.ponies.room_emotes", "both", pack(&["a"]))
            .await;
    }
    f.store
        .upsert_account_data(&AccountDataUpsert {
            account_id: f.account,
            room_id: None,
            event_type: "m.image_pack.rooms",
            content: json!({ "rooms": {
                room("unknown"): { "s": {}, "gone": {} }, room("left"): { "": {} },
            } }),
        })
        .await
        .unwrap();
    let (status, body) = f.send("GET", "/image-packs", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let packs = body["data"]["packs"].as_array().unwrap();
    assert_eq!(packs.len(), 9);
    let marked = |field: &str| -> Vec<String> {
        packs
            .iter()
            .filter(|pack| pack[field] == true)
            .map(|pack| {
                format!(
                    "{}/{}",
                    pack["room_id"].as_str().unwrap(),
                    pack["state_key"].as_str().unwrap()
                )
            })
            .collect()
    };
    assert_eq!(
        marked("can_edit"),
        ["!legacy-only:localhost/l", "!stable-only:localhost/s"]
    );
    assert_eq!(marked("enabled"), ["!unknown:localhost/s"]);
    assert!(packs.iter().all(|pack| pack["images"].is_null()));
    assert_eq!(
        body["data"]["unavailable"],
        json!([
            { "room_id": room("left"), "state_key": "", "joined": false },
            { "room_id": room("unknown"), "state_key": "gone", "joined": true },
        ])
    );

    for (name, can_add) in [("stable-only", true), ("legacy-only", false)] {
        let path = format!("/rooms/{}/image-packs", room(name));
        let (_, body) = f.send("GET", &path, None).await;
        assert_eq!(body["data"]["can_add"], can_add, "{name}");
        assert_eq!(body["data"]["packs"].as_array().unwrap().len(), 3);
    }
    let unknown = format!("/v1/accounts/{}/image-packs", Uuid::new_v4());
    assert_eq!(get(&f.app, &unknown).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn one_pack_is_read_by_any_state_key() {
    let f = Fixture::new(StubPacks::default()).await;
    let path = format!("/rooms/{ROOM}/image-packs");
    assert_eq!(f.send("GET", &path, None).await.0, StatusCode::NOT_FOUND);
    f.join(ROOM).await;
    for key in ["", "a/b?c"] {
        f.state(ROOM, "m.room.image_pack", key, pack(&[" odd ", "x"]))
            .await;
    }
    for (query, key) in [("", ""), ("a%2Fb%3Fc", "a/b?c")] {
        let (status, body) = f
            .send("GET", &format!("{path}?state_key={query}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let packs = body["data"]["packs"].as_array().unwrap();
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0]["state_key"], key);
        // The exact key, which is what an edit has to name.
        assert_eq!(packs[0]["images"][0]["shortcode"], " odd ");
    }
    let (status, _) = f
        .send("GET", &format!("{path}?state_key=absent"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_create_takes_a_uuid_and_returns_the_whole_pack() {
    let f = Fixture::new(StubPacks::default()).await;
    let key = Uuid::new_v4();
    let (status, body) = f
        .send(
            "POST",
            "/image-packs",
            Some(json!({
                "state_key": key, "display_name": "Cats", "attribution": " ",
                "usage": ["sticker"],
                "images": [{
                    "shortcode": "cat", "url": "mxc://localhost/cat",
                    "info": { "w": 3, "h": 2, "mimetype": "image/png" },
                }],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pack = &body["data"];
    assert_eq!(pack["state_key"], key.to_string());
    assert_eq!(pack["event_id"], "$written");
    assert_eq!(pack["usage"], json!(["sticker"]));
    assert_eq!(pack["images"][0]["shortcode"], " cat ");
    assert_eq!(pack["unusable_shortcodes"], json!(["bad"]));
    assert_eq!(
        (&pack["image_count"], &pack["partial"]),
        (&json!(1), &json!(true))
    );
    {
        let created = f.packs.created.lock().unwrap();
        let [new] = created.as_slice() else {
            panic!("one create, not {created:?}");
        };
        assert_eq!((new.room_id.as_deref(), new.enable), (None, false));
        assert_eq!(new.edit.display_name, Some(Some("Cats".to_owned())));
        assert_eq!(new.edit.attribution, None, "a blank credit is none");
        assert_eq!(
            new.edit.set[0].info,
            Some(json!({ "w": 3, "h": 2, "mimetype": "image/png" }))
        );
    }
    let (status, _) = f
        .send("POST", "/image-packs", Some(json!({ "state_key": "cats" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A field left out is left alone, and a null one is removed.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_edit_tells_null_from_absent() {
    let f = Fixture::new(StubPacks::default()).await;
    let path = format!("/rooms/{ROOM}/image-packs");
    let (status, body) = f
        .send(
            "PATCH",
            &path,
            Some(json!({
                "state_key": "", "display_name": null, "attribution": "Me",
                "usage": [], "remove": ["a"], "rename": [{ "from": "b", "to": "c" }],
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.packs.calls(), [format!("edit {ROOM} ''")]);
    let edits = f.packs.edits.lock().unwrap();
    let edit = &edits[0];
    assert_eq!(edit.display_name, Some(None));
    assert_eq!(edit.avatar_url, None);
    assert_eq!(edit.attribution, Some(Some("Me".to_owned())));
    assert_eq!(
        edit.usage,
        Some(PackUsage {
            emoticon: false,
            sticker: false
        })
    );
    assert_eq!(edit.remove, ["a"]);
    assert_eq!(edit.rename, [("b".to_owned(), "c".to_owned())]);
    assert!(!edit.replace);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn refusals_name_what_is_wrong() {
    let f = Fixture::new(StubPacks::default()).await;
    let path = format!("/rooms/{ROOM}/image-packs");
    let names = vec!["cat".to_owned()];
    for (err, status, code, shortcodes) in [
        (
            PackError::ShortcodesTaken(names.clone()),
            409,
            "image_pack_shortcode_taken",
            json!(["cat"]),
        ),
        (
            PackError::ShortcodesMissing(names),
            409,
            "image_pack_shortcode_missing",
            json!(["cat"]),
        ),
        (
            PackError::TooLarge("big".to_owned()),
            413,
            "image_pack_too_large",
            Value::Null,
        ),
        (
            PackError::Invalid("no".to_owned()),
            400,
            "bad_request",
            Value::Null,
        ),
    ] {
        *f.packs.fail.lock().unwrap() = Some(SendError::ImagePack(err));
        let (got, body) = f
            .send("PATCH", &path, Some(json!({ "state_key": "" })))
            .await;
        assert_eq!(got.as_u16(), status, "{body}");
        assert_eq!(body["error"]["code"], code);
        assert_eq!(body["shortcodes"], shortcodes);
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn enabling_and_deleting_address_any_state_key() {
    let f = Fixture::new(StubPacks::default()).await;
    let body = json!({ "room_id": ROOM, "state_key": "", "enabled": false });
    let (status, _) = f.send("PUT", "/image-packs/enabled", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    let path = format!("/rooms/{ROOM}/image-packs");
    assert_eq!(
        f.send("DELETE", &path, None).await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, _) = f
        .send("DELETE", &format!("{path}?state_key=a%2Fb"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.packs.calls(),
        [
            format!("enable {ROOM} '' false"),
            format!("delete {ROOM} 'a/b'")
        ]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_uploaded_image_is_used_up_only_when_it_works() {
    let f = Fixture::new(StubPacks::default()).await;
    let upload = Uuid::new_v4();
    let send = || {
        f.send(
            "POST",
            "/image-packs/images",
            Some(json!({ "upload_id": upload })),
        )
    };
    *f.packs.fail.lock().unwrap() = Some(SendError::Upstream("down".to_owned()));
    assert_eq!(send().await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(f.uploads.releases(), [(f.account, upload)]);
    let (status, body) = send().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["url"], "mxc://localhost/uploaded");
    assert_eq!(body["data"]["info"]["mimetype"], "image/png");
    assert_eq!(body["data"]["info"]["w"], 2);
    assert_eq!(f.uploads.completes(), [(f.account, upload)]);
}

/// Creating a pack is several requests to the homeserver, and the client going
/// away must not stop it between them.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_write_outlives_its_request() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let f = Fixture::new(StubPacks {
        gate: Some(gate.clone()),
        ..StubPacks::default()
    })
    .await;
    let body = json!({ "room_id": ROOM, "state_key": "", "enabled": true });
    let request = f.send("PUT", "/image-packs/enabled", Some(body));
    let dropped = tokio::time::timeout(std::time::Duration::from_millis(300), request).await;
    assert!(dropped.is_err(), "the write is held up");
    gate.notify_one();
    let done = async {
        while f.packs.calls.lock().unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), done)
        .await
        .expect("the write goes on without its request");
}
