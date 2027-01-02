//! DB-gated tests for what managing image packs reads and keeps (ADR 0156).
//!
//! ```sh
//! docker compose up -d postgres
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store --test image_pack_management -- --ignored
//! ```

mod common;

use axon_store::{AccountDataUpsert, EnabledImagePack, RoomStateUpsert, Store};
use common::{migrated_store, test_account};
use serde_json::{json, Value};
use uuid::Uuid;

const STABLE: &str = "m.room.image_pack";
const LEGACY: &str = "im.ponies.room_emotes";

struct Account {
    store: Store,
    id: Uuid,
    me: String,
}

impl Account {
    async fn new() -> Self {
        let store = migrated_store().await;
        let id = test_account(&store, "manage-packs").await;
        let me = store.get_account(id).await.unwrap().unwrap().user_id;
        Self { store, id, me }
    }

    async fn state(&self, room: &str, kind: &str, key: &str, sender: &str, content: Value) {
        self.store
            .upsert_room_state(&RoomStateUpsert {
                account_id: self.id,
                room_id: room,
                event_type: kind,
                state_key: key,
                event_id: &format!("${}", Uuid::new_v4()),
                sender,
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
            &self.me,
            json!({ "membership": "join" }),
        )
        .await;
    }

    async fn pack_room(&self, room: &str, creator: &str, kind: &str) {
        self.state(room, "m.room.create", "", creator, json!({ "type": kind }))
            .await;
    }

    async fn pack(&self, room: &str, kind: &str, key: &str, content: Value) {
        self.state(room, kind, key, "@someone:localhost", content)
            .await;
    }

    async fn data(&self, kind: &str, content: Value) {
        self.store
            .upsert_account_data(&AccountDataUpsert {
                account_id: self.id,
                room_id: None,
                event_type: kind,
                content,
            })
            .await
            .unwrap();
    }

    /// Each listed pack as `room/key type`, with its marks.
    async fn listed(&self, room: Option<&str>) -> Vec<String> {
        let listing = self
            .store
            .list_image_packs(self.id, room, None, false)
            .await
            .unwrap();
        assert!(!listing.truncated);
        listing
            .packs
            .iter()
            .map(|pack| {
                assert!(pack.pack.as_ref().is_none_or(|pack| pack.images.is_empty()));
                let mut line = format!(
                    "{}/{} {} {}",
                    pack.room_id.as_deref().unwrap_or("-"),
                    pack.state_key.as_deref().unwrap_or("-"),
                    pack.event_type,
                    pack.image_count
                );
                for (mark, on) in [
                    (" own", pack.own),
                    (" enabled", pack.enabled),
                    (" copied", pack.has_legacy_copy),
                    (" unreadable", pack.pack.is_none()),
                ] {
                    if on {
                        line.push_str(mark);
                    }
                }
                line
            })
            .collect()
    }
}

fn images(names: &[&str]) -> Value {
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

#[tokio::test]
#[ignore = "requires Postgres"]
async fn lists_every_pack_the_account_can_manage() {
    let a = Account::new().await;
    for room in ["!a:localhost", "!b:localhost", "!mine:localhost"] {
        a.join(room).await;
    }
    a.pack("!a:localhost", STABLE, "", images(&["x", "y"]))
        .await;
    a.pack("!a:localhost", LEGACY, "", images(&["x"])).await;
    a.pack("!a:localhost", LEGACY, "old", images(&[])).await;
    a.pack("!b:localhost", STABLE, "gone", json!({})).await;
    a.pack("!b:localhost", LEGACY, "gone", images(&["x"])).await;
    a.pack("!b:localhost", STABLE, "odd", json!({ "images": 3 }))
        .await;
    a.pack_room("!mine:localhost", &a.me, "com.beeper.image_pack")
        .await;
    a.pack("!mine:localhost", STABLE, "k", images(&["x"])).await;
    a.pack("!elsewhere:localhost", STABLE, "", images(&["x"]))
        .await;
    a.data("im.ponies.user_emotes", images(&["x", "y", "z"]))
        .await;
    a.data(
        "m.image_pack.rooms",
        json!({ "rooms": {
            "!a:localhost": { "old": {} },
            "!b:localhost": { "gone": {} },
            "!elsewhere:localhost": { "": {} },
            "!mine:localhost": { "k": {} },
        } }),
    )
    .await;
    assert_eq!(
        a.listed(None).await,
        [
            "-/- im.ponies.user_emotes 3",
            "!a:localhost/ m.room.image_pack 2 copied",
            "!a:localhost/old im.ponies.room_emotes 0 enabled",
            "!b:localhost/odd m.room.image_pack 0 unreadable",
            "!mine:localhost/k m.room.image_pack 1 own enabled",
        ]
    );
    assert_eq!(
        a.listed(Some("!b:localhost")).await,
        ["!b:localhost/odd m.room.image_pack 0 unreadable"]
    );
    assert!(a.listed(Some("!elsewhere:localhost")).await.is_empty());

    let one = a
        .store
        .list_image_packs(a.id, Some("!a:localhost"), Some(""), true)
        .await
        .unwrap();
    assert_eq!(one.packs.len(), 1);
    assert_eq!(one.packs[0].pack.as_ref().unwrap().images.len(), 2);

    let entry = |room: &str, key: &str, joined, available| EnabledImagePack {
        room_id: room.to_owned(),
        state_key: key.to_owned(),
        joined,
        available,
    };
    assert_eq!(
        a.store.enabled_image_packs(a.id).await.unwrap(),
        (
            vec![
                entry("!a:localhost", "old", true, true),
                entry("!b:localhost", "gone", true, false),
                entry("!elsewhere:localhost", "", false, false),
                entry("!mine:localhost", "k", true, true),
            ],
            false
        )
    );
}

/// More packs than one page, in rooms whose IDs and keys a locale would order
/// differently.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn paging_returns_each_pack_once() {
    let a = Account::new().await;
    let mut expected = Vec::new();
    for room in ["!B:localhost", "!a:localhost", "!é:localhost"] {
        a.join(room).await;
        for i in 0..50 {
            let key = format!("{}{i:02}", if i % 2 == 0 { "K" } else { "k" });
            a.pack(room, STABLE, &key, images(&["x"])).await;
            expected.push(format!("{room}/{key} m.room.image_pack 1"));
        }
    }
    expected.sort();
    assert_eq!(a.listed(None).await, expected);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn own_rooms_are_the_accounts_own_and_the_stored_one_comes_first() {
    let a = Account::new().await;
    for (room, creator, kind, joined) in [
        (
            "!1:localhost",
            "@bob:localhost",
            "com.beeper.image_pack",
            true,
        ),
        (
            "!2:localhost",
            a.me.as_str(),
            "com.beeper.image_pack",
            false,
        ),
        ("!3:localhost", a.me.as_str(), "m.space", true),
        ("!4:localhost", a.me.as_str(), "com.beeper.image_pack", true),
        ("!5:localhost", a.me.as_str(), "com.beeper.image_pack", true),
    ] {
        a.pack_room(room, creator, kind).await;
        if joined {
            a.join(room).await;
        }
    }
    let candidates = || a.store.own_image_pack_room_candidates(a.id);
    assert_eq!(
        candidates().await.unwrap(),
        ["!4:localhost", "!5:localhost"]
    );
    a.store
        .set_own_image_pack_room(a.id, "!5:localhost")
        .await
        .unwrap();
    assert_eq!(
        candidates().await.unwrap(),
        ["!5:localhost", "!4:localhost"]
    );
    // One that has not synced.
    a.store
        .set_own_image_pack_room(a.id, "!new:localhost")
        .await
        .unwrap();
    assert_eq!(
        candidates().await.unwrap(),
        ["!new:localhost", "!4:localhost", "!5:localhost"]
    );
    for (room, own) in [
        ("!new:localhost", true),
        ("!4:localhost", true),
        ("!1:localhost", false),
        ("!3:localhost", false),
    ] {
        let found = a.store.is_own_image_pack_room(a.id, room).await.unwrap();
        assert_eq!(found, own, "{room}");
    }
    let other = test_account(&a.store, "manage-packs-other").await;
    assert!(a
        .store
        .own_image_pack_room_candidates(other)
        .await
        .unwrap()
        .is_empty());
}

/// A pack can be listed before the room made for it has synced. The user has
/// not left that room, until they have.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_new_own_room_counts_as_joined_until_sync_says_otherwise() {
    const NEW: &str = "!new:localhost";
    let a = Account::new().await;
    a.data(
        "m.image_pack.rooms",
        json!({"rooms": {NEW: {"k": {}}, "!other:localhost": {"": {}}}}),
    )
    .await;
    let joined = || async {
        let (packs, _) = a.store.enabled_image_packs(a.id).await.unwrap();
        assert!(packs.iter().all(|pack| !pack.available));
        packs.iter().map(|pack| pack.joined).collect::<Vec<_>>()
    };
    assert_eq!(joined().await, [false, false]);
    a.store.set_own_image_pack_room(a.id, NEW).await.unwrap();
    assert_eq!(joined().await, [true, false]);
    a.join(NEW).await;
    assert_eq!(joined().await, [true, false]);
    let left = json!({ "membership": "leave" });
    a.state(NEW, "m.room.member", &a.me, &a.me, left).await;
    assert_eq!(joined().await, [false, false]);
    // Leaving also removes what Axon stored of the room, with its membership.
    a.store.purge_room(a.id, NEW).await.unwrap();
    assert_eq!(joined().await, [false, false]);
}
