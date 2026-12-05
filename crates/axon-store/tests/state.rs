//! Integration tests for the room-state and account-data projections.
//!
//! Like the event-store tests these need a running Postgres and are `#[ignore]`d
//! by default. Run them with:
//!
//! ```sh
//! docker compose up -d postgres
//! # 5432 is the default; use your compose host port (e.g. 5433 if 5432 is taken).
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store -- --ignored
//! ```

mod common;

use axon_store::{AccountDataUpsert, MemberAvatarObservation, RoomStateRedaction, RoomStateUpsert};
use common::test_account;
use serde_json::json;
use sqlx_core::row::Row;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_profile_avatar_is_fenced_by_join_and_lookup_order() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "avatar-fallback").await;
    let owner = store.get_account(account_id).await.unwrap().unwrap();
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let mut own_join = RoomStateUpsert {
        account_id,
        room_id: &room_id,
        event_type: "m.room.member",
        state_key: &owner.user_id,
        event_id: "$own-join:localhost",
        sender: &owner.user_id,
        origin_ts: 1,
        content: Some(json!({"membership": "join"})),
    };
    let member = RoomStateUpsert {
        state_key: "@peer:localhost",
        event_id: "$member:localhost",
        sender: "@peer:localhost",
        content: own_join.content.clone(),
        ..own_join
    };
    store.upsert_room_state(&own_join).await.unwrap();
    store.upsert_room_state(&member).await.unwrap();

    let begin_lookup = || store.begin_member_avatar_lookup(account_id, &room_id);
    let first = begin_lookup().await.unwrap().unwrap();
    let second = begin_lookup().await.unwrap().unwrap();
    let third = begin_lookup().await.unwrap().unwrap();
    let fourth = begin_lookup().await.unwrap().unwrap();
    let mxc = "mxc://hs/profile";
    let avatar = MemberAvatarObservation {
        state_key: member.state_key,
        member_event_id: member.event_id,
        avatar_url: Some(mxc),
    };
    let absent = MemberAvatarObservation {
        avatar_url: None,
        ..avatar
    };
    let different = MemberAvatarObservation {
        avatar_url: Some("mxc://hs/superseded-profile"),
        ..avatar
    };
    for (lookup, observation, disclosed, authorized) in [
        (&third, &avatar, true, true),
        (&first, &avatar, true, true),
        (&second, &different, false, true),
        (&fourth, &absent, false, false),
        (&second, &avatar, false, false),
    ] {
        let exposed = store
            .record_member_avatar_observations(lookup, std::slice::from_ref(observation))
            .await
            .unwrap();
        assert_eq!(!exposed.is_empty(), disclosed);
        assert_eq!(
            store
                .room_state_authorizes_avatar(account_id, mxc)
                .await
                .unwrap(),
            authorized
        );
    }

    let prior_join = begin_lookup().await.unwrap().unwrap();
    store
        .record_member_avatar_observations(&prior_join, std::slice::from_ref(&avatar))
        .await
        .unwrap();
    own_join.event_id = "$own-rejoin:localhost";
    own_join.origin_ts = 2;
    store.upsert_room_state(&own_join).await.unwrap();
    assert!(!store
        .room_state_authorizes_avatar(account_id, mxc)
        .await
        .unwrap());
    assert!(store
        .record_member_avatar_observations(&prior_join, &[avatar])
        .await
        .unwrap()
        .is_empty());

    common::cleanup_account(&pool, account_id).await;
}

/// Room state upserts in place: re-setting a tuple overwrites the prior value,
/// and distinct (event_type, state_key) tuples coexist.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_upserts_current_value() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "rs").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // m.room.name (singleton: state_key "").
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$name1:localhost",
            sender: "@alice:localhost",
            origin_ts: 1_000,
            content: Some(json!({ "name": "First" })),
        })
        .await
        .expect("name v1");

    // A member tuple (state_key = user id) — distinct tuple, coexists.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.member",
            state_key: "@bob:localhost",
            event_id: "$mem1:localhost",
            sender: "@bob:localhost",
            origin_ts: 1_100,
            content: Some(json!({ "membership": "join" })),
        })
        .await
        .expect("member");

    // Newer name overwrites the singleton.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$name2:localhost",
            sender: "@alice:localhost",
            origin_ts: 2_000,
            content: Some(json!({ "name": "Renamed" })),
        })
        .await
        .expect("name v2");

    let name = store
        .room_state(account_id, &room_id, "m.room.name", "")
        .await
        .expect("read name")
        .expect("name present");
    assert_eq!(name.content.unwrap()["name"], "Renamed");
    assert_eq!(name.event_id, "$name2:localhost");

    // Both tuples are present; the member row is untouched by the name update.
    let member = store
        .room_state(account_id, &room_id, "m.room.member", "@bob:localhost")
        .await
        .expect("read member")
        .expect("member present");
    assert_eq!(member.content.unwrap()["membership"], "join");

    common::cleanup_account(&pool, account_id).await;
}

/// The freshness guard: an event with an older origin_ts must not clobber newer
/// state, regardless of arrival order.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_freshness_guard_rejects_older() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "fresh").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // Newer first, then an older replay arrives.
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.topic",
            state_key: "",
            event_id: "$new:localhost",
            sender: "@alice:localhost",
            origin_ts: 5_000,
            content: Some(json!({ "topic": "current" })),
        })
        .await
        .expect("set newer topic");
    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.topic",
            state_key: "",
            event_id: "$old:localhost",
            sender: "@alice:localhost",
            origin_ts: 1_000,
            content: Some(json!({ "topic": "stale" })),
        })
        .await
        .expect("set older topic");

    let topic = store
        .room_state(account_id, &room_id, "m.room.topic", "")
        .await
        .expect("read topic")
        .expect("topic present");
    assert_eq!(topic.content.unwrap()["topic"], "current");
    assert_eq!(
        topic.event_id, "$new:localhost",
        "older replay clobbered newer state"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Upsert without a local user or purge, and report whether the tuple changed.
async fn changed(
    store: &axon_store::Store,
    state: RoomStateUpsert<'_>,
    evidence: RoomStateRedaction<'_>,
) -> bool {
    store
        .upsert_room_state_with_redaction_and_purge(&state, None, evidence, false)
        .await
        .expect("upsert")
        .changed
}

/// The upsert reports a change only when the stored tuple differs afterwards,
/// which is what `room_details.changed` announces (ADR 0126 decision 5).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_upsert_reports_only_real_changes() {
    let store = common::migrated_store().await;
    let account_id = test_account(&store, "rs-changed").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());
    let acl = |event_id: &'static str, origin_ts: i64, deny: &str| RoomStateUpsert {
        account_id,
        room_id: &room_id,
        event_type: "m.room.server_acl",
        state_key: "",
        event_id,
        sender: "@alice:localhost",
        origin_ts,
        content: Some(json!({ "allow": ["*"], "deny": [deny] })),
    };
    let unknown = RoomStateRedaction::Unknown;
    let redacted = RoomStateRedaction::Redacted {
        event_id: Some("$redaction:localhost"),
    };

    assert!(
        changed(&store, acl("$acl1", 10, "evil.example"), unknown).await,
        "insert"
    );
    assert!(
        !changed(&store, acl("$acl1", 10, "evil.example"), unknown).await,
        "identical rewrite"
    );
    assert!(
        !changed(&store, acl("$acl0", 5, "old.example"), unknown).await,
        "older state the freshness guard refuses"
    );
    assert!(
        changed(&store, acl("$acl2", 20, "worse.example"), unknown).await,
        "replacement"
    );
    let mut pruned = acl("$acl2", 20, "worse.example");
    pruned.content = Some(json!({}));
    assert!(
        changed(&store, pruned, redacted).await,
        "redaction evidence"
    );
    assert!(
        !changed(&store, acl("$acl2", 20, "worse.example"), unknown).await,
        "an original replay cannot undo redaction, so it changes nothing"
    );
    let stored = store
        .room_state(account_id, &room_id, "m.room.server_acl", "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (stored.event_id.as_str(), stored.content, stored.redacted),
        ("$acl2", Some(json!({})), Some(true))
    );
}

/// `room_state_of_type` returns every state_key of one type, ordered — e.g. a
/// membership list.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_of_type_lists_members() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "members").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    for user in ["@carol:localhost", "@alice:localhost", "@bob:localhost"] {
        store
            .upsert_room_state(&RoomStateUpsert {
                account_id,
                room_id: &room_id,
                event_type: "m.room.member",
                state_key: user,
                event_id: &format!("$m-{user}"),
                sender: user,
                origin_ts: 1_000,
                content: Some(json!({ "membership": "join" })),
            })
            .await
            .expect("member");
    }

    let members = store
        .room_state_of_type(account_id, &room_id, "m.room.member")
        .await
        .expect("members");
    let keys: Vec<&str> = members.iter().map(|m| m.state_key.as_str()).collect();
    // Ordered by state_key ascending.
    assert_eq!(
        keys,
        ["@alice:localhost", "@bob:localhost", "@carol:localhost"]
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Account data: global and per-room scopes are distinct, both upsert in place,
/// and a global row reads back with `room_id == None`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn account_data_global_and_room_scopes() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "ad").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    // Global m.direct.
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: None,
            event_type: "m.direct",
            content: json!({ "@bob:localhost": [room_id] }),
        })
        .await
        .expect("global direct");

    // Per-room m.fully_read — same account, different scope, must not collide
    // with global even if a type name overlapped.
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: Some(&room_id),
            event_type: "m.fully_read",
            content: json!({ "event_id": "$read1:localhost" }),
        })
        .await
        .expect("room fully_read v1");

    // Update the per-room marker in place.
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: Some(&room_id),
            event_type: "m.fully_read",
            content: json!({ "event_id": "$read2:localhost" }),
        })
        .await
        .expect("room fully_read v2");

    let global = store
        .account_data(account_id, None, "m.direct")
        .await
        .expect("read global")
        .expect("global present");
    assert_eq!(global.room_id, None, "global scope reads back as None");
    assert_eq!(global.content["@bob:localhost"][0], room_id.as_str());

    let room = store
        .account_data(account_id, Some(&room_id), "m.fully_read")
        .await
        .expect("read room")
        .expect("room present");
    assert_eq!(room.room_id.as_deref(), Some(room_id.as_str()));
    assert_eq!(room.content["event_id"], "$read2:localhost");

    // A global lookup for the per-room type finds nothing — scopes don't bleed.
    assert!(store
        .account_data(account_id, None, "m.fully_read")
        .await
        .expect("read global fully_read")
        .is_none());

    common::cleanup_account(&pool, account_id).await;
}

/// Both projections cascade-delete with their account.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn state_and_account_data_cascade_with_account() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "cascade").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    store
        .upsert_room_state(&RoomStateUpsert {
            account_id,
            room_id: &room_id,
            event_type: "m.room.name",
            state_key: "",
            event_id: "$n:localhost",
            sender: "@alice:localhost",
            origin_ts: 1,
            content: Some(json!({ "name": "Doomed" })),
        })
        .await
        .expect("state");
    store
        .upsert_account_data(&AccountDataUpsert {
            account_id,
            room_id: None,
            event_type: "m.direct",
            content: json!({}),
        })
        .await
        .expect("account data");

    common::cleanup_account(&pool, account_id).await;

    // After the account is gone, both projections are empty for it.
    for table in ["room_state", "account_data"] {
        let n: i64 = sqlx_core::query::query(&format!(
            "SELECT count(*) AS c FROM {table} WHERE account_id = $1"
        ))
        .bind(account_id)
        .fetch_one(&pool)
        .await
        .expect("count")
        .try_get("c")
        .expect("c");
        assert_eq!(n, 0, "{table} should cascade-delete with the account");
    }
}

/// `apply_room_tag` creates the `m.tag` row, merges a second tag without
/// clobbering the first, and `remove_room_tag` drops only the named key
/// (ADR 0103 write-path upsert).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn apply_and_remove_room_tag_merges_json() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = test_account(&store, "tag-upsert").await;
    let room_id = format!("!room-{}:localhost", Uuid::new_v4());

    let content = store
        .apply_room_tag(account_id, &room_id, "m.favourite", Some(0.5))
        .await
        .expect("set favourite");
    assert_eq!(content["tags"]["m.favourite"]["order"], 0.5);

    let content = store
        .apply_room_tag(account_id, &room_id, "u.work", None)
        .await
        .expect("set custom");
    assert_eq!(content["tags"]["m.favourite"]["order"], 0.5);
    assert_eq!(content["tags"]["u.work"], json!({}));

    let content = store
        .remove_room_tag(account_id, &room_id, "m.favourite")
        .await
        .expect("remove favourite")
        .expect("row existed");
    assert!(content["tags"].get("m.favourite").is_none());
    assert_eq!(content["tags"]["u.work"], json!({}));

    let row = store
        .account_data(account_id, Some(&room_id), "m.tag")
        .await
        .expect("read")
        .expect("present");
    assert_eq!(row.content, content);

    let missing = format!("!never-{}:localhost", Uuid::new_v4());
    assert!(
        store
            .remove_room_tag(account_id, &missing, "m.favourite")
            .await
            .expect("no-op remove")
            .is_none(),
        "unpinning a room with no m.tag row must not insert one"
    );
    assert!(store
        .account_data(account_id, Some(&missing), "m.tag")
        .await
        .expect("read missing")
        .is_none());

    common::cleanup_account(&pool, account_id).await;
}

/// Concurrent handlers serialize on the tuple's ON CONFLICT row lock: neither
/// arrival order may clear redaction evidence or restore original content.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_redaction_concurrent_replay() {
    let store = common::migrated_store().await;
    let account_id = test_account(&store, "redaction-race").await;
    let room_id = format!("!redaction-race-{}:localhost", Uuid::new_v4());
    let original = RoomStateUpsert {
        account_id,
        room_id: &room_id,
        event_type: "m.room.power_levels",
        state_key: "",
        event_id: "$race:localhost",
        sender: "@alice:localhost",
        origin_ts: 10,
        content: Some(json!({"ban": 50, "invite": 99})),
    };
    let redacted = RoomStateUpsert {
        content: Some(json!({"ban": 50})),
        ..original
    };
    let (first, second) = tokio::join!(
        store.upsert_room_state_with_redaction(&original, None, RoomStateRedaction::Unknown),
        store.upsert_room_state_with_redaction(
            &redacted,
            None,
            RoomStateRedaction::Redacted {
                event_id: Some("$redaction:localhost")
            }
        ),
    );
    first.unwrap();
    second.unwrap();
    let row = store
        .room_state(account_id, &room_id, "m.room.power_levels", "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.redacted, Some(true));
    assert_eq!(
        row.redaction_event_id.as_deref(),
        Some("$redaction:localhost")
    );
    assert_eq!(row.content, Some(json!({"ban": 50})));
    // A legacy/evidence-free caller also cannot resurrect the same event.
    store.upsert_room_state(&original).await.unwrap();
    let row = store
        .room_state(account_id, &room_id, "m.room.power_levels", "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.redacted, Some(true));
    assert_eq!(row.content, Some(json!({"ban": 50})));
    store.delete_account_row(account_id).await.unwrap();
}

/// Keyset sweeps stay bounded/account-scoped, and SDK repair updates both the
/// state and its shared room-list display projection without resurrecting rows.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn redacted_state_repair_updates_shared_display_and_pages_rooms() {
    let store = common::migrated_store().await;
    let account_id = test_account(&store, "redaction-display").await;
    let other = test_account(&store, "redaction-other").await;
    let mut rooms = Vec::new();
    for _ in 0..5 {
        let room = format!("!redaction-display-{}:localhost", Uuid::new_v4());
        common::insert_message(&store, account_id, &room, 1, "fixture").await;
        rooms.push(room);
    }
    common::insert_message(&store, other, "!other:localhost", 1, "fixture").await;
    rooms.sort();
    let link = RoomStateUpsert {
        account_id,
        room_id: &rooms[1],
        event_type: "m.space.parent",
        state_key: "!parent:localhost",
        event_id: "$parent:localhost",
        sender: "@alice:localhost",
        origin_ts: 2,
        content: Some(json!({"via":["localhost"]})),
    };
    store.upsert_room_state(&link).await.unwrap();
    let first = store
        .state_reconciliation_rooms(account_id, "", true)
        .await
        .unwrap();
    assert_eq!(
        first,
        rooms[..4]
            .iter()
            .enumerate()
            .map(|(i, room)| (room.clone(), i == 1))
            .collect::<Vec<_>>()
    );
    let second = store
        .state_reconciliation_rooms(account_id, &first.last().unwrap().0, true)
        .await
        .unwrap();
    assert_eq!(second, [(rooms[4].clone(), false)]);
    let without_probes = store
        .state_reconciliation_rooms(account_id, "", false)
        .await
        .unwrap();
    assert_eq!(
        without_probes,
        rooms[..4]
            .iter()
            .map(|room| (room.clone(), false))
            .collect::<Vec<_>>()
    );
    let mut state = RoomStateUpsert {
        account_id,
        room_id: &rooms[0],
        event_type: "m.room.canonical_alias",
        state_key: "",
        event_id: "$alias:localhost",
        sender: "@alice:localhost",
        origin_ts: 2,
        content: Some(json!({"alias":"#fixture:localhost"})),
    };
    store.upsert_room_state(&state).await.unwrap();
    for (account, room, target, types, expected) in [
        (
            account_id,
            rooms[0].as_str(),
            "$alias:localhost",
            vec!["m.room.canonical_alias"],
            true,
        ),
        (
            other,
            rooms[0].as_str(),
            "$alias:localhost",
            vec!["m.room.canonical_alias"],
            false,
        ),
        (
            account_id,
            rooms[1].as_str(),
            "$alias:localhost",
            vec!["m.room.canonical_alias"],
            false,
        ),
        (
            account_id,
            rooms[0].as_str(),
            "$message:localhost",
            vec!["m.room.canonical_alias"],
            false,
        ),
        (
            account_id,
            rooms[0].as_str(),
            "$alias:localhost",
            vec!["m.room.member"],
            false,
        ),
    ] {
        assert_eq!(
            store
                .is_state_reconciliation_target(account, room, target, &types)
                .await
                .unwrap(),
            expected
        );
    }
    assert!(store
        .list_rooms(Some(account_id))
        .await
        .unwrap()
        .iter()
        .any(|r| r.canonical_alias.as_deref() == Some("#fixture:localhost")));
    state.content = Some(json!({}));
    assert!(store
        .reconcile_redacted_room_state(&state, Some("$redaction:localhost"))
        .await
        .unwrap());
    assert!(store
        .list_rooms(Some(account_id))
        .await
        .unwrap()
        .iter()
        .all(|r| r.canonical_alias.is_none()));
    // Neither another account nor a missing tuple can be inserted by repair.
    state.account_id = other;
    assert!(!store
        .reconcile_redacted_room_state(&state, None)
        .await
        .unwrap());
    assert!(store
        .room_state(other, &rooms[0], "m.room.canonical_alias", "")
        .await
        .unwrap()
        .is_none());
    store.delete_account_row(account_id).await.unwrap();
    store.delete_account_row(other).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_state_redaction_both_ordered_deliveries() {
    let store = common::migrated_store().await;
    let account_id = test_account(&store, "redaction-ordered").await;
    for redacted_first in [false, true] {
        let room = format!("!ordered-{}:localhost", Uuid::new_v4());
        for redacted in [redacted_first, !redacted_first] {
            let state = RoomStateUpsert {
                account_id,
                room_id: &room,
                event_type: "m.room.power_levels",
                state_key: "",
                event_id: "$ordered:localhost",
                sender: "@alice:localhost",
                origin_ts: 2,
                content: Some(if redacted {
                    json!({"ban":50})
                } else {
                    json!({"ban":50,"invite":99})
                }),
            };
            let evidence = if redacted {
                RoomStateRedaction::Redacted {
                    event_id: Some("$redaction:localhost"),
                }
            } else {
                RoomStateRedaction::Unknown
            };
            store
                .upsert_room_state_with_redaction(&state, None, evidence)
                .await
                .unwrap();
        }
        let row = store
            .room_state(account_id, &room, "m.room.power_levels", "")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.redacted, Some(true));
        assert_eq!(row.content, Some(json!({"ban":50})));
    }
    store.delete_account_row(account_id).await.unwrap();
}
