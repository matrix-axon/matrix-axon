//! ADR 0147 bridge configuration through the authenticated router and Postgres.
use super::*;

async fn account(store: &Store) -> Uuid {
    store
        .upsert_account(
            &format!("@bridge-test-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap()
        .account_id
}

fn path(account_id: Uuid, room_id: &str) -> String {
    format!("/v1/accounts/{account_id}/rooms/{room_id}/bridge")
}

async fn select(app: &axum::Router, uri: &str, id: &str) -> StatusCode {
    request(
        app,
        "PUT",
        uri,
        Some(json!({"bridge_user_id": id})),
        Some(&bearer()),
    )
    .await
    .0
}

async fn assert_selection(app: &axum::Router, uri: &str, expected: Option<&str>) {
    assert_eq!(
        get(app, uri).await,
        (
            StatusCode::OK,
            json!({"data": {"bridge_user_id": expected}})
        )
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_selection_is_explicit_durable_and_scoped() {
    let db = store().await;
    let a = account(&db).await;
    let b = account(&db).await;
    let room = "!shared:localhost";
    let other = "!other:localhost";
    let uri = path(a, room);
    let app = read_app(db.clone());
    insert_message(&db, a, room, 1, "shared").await;
    insert_message(&db, a, other, 2, "other").await;
    assert_selection(&app, &uri, None).await;
    assert_eq!(
        select(&app, &path(b, room), "@bot:localhost").await,
        StatusCode::NOT_FOUND
    );
    insert_message(&db, b, room, 1, "shared").await;

    // Matrix server names are case-sensitive, even when DNS resolves both.
    for id in ["@bot:localhost", "@bot:localhost", "@bot:Localhost"] {
        assert_eq!(select(&app, &uri, id).await, StatusCode::NO_CONTENT);
        assert_selection(&app, &uri, Some(id)).await;
    }
    assert_selection(&app, &path(b, room), None).await;
    assert_selection(&app, &path(a, other), None).await;
    assert!(
        !db.get_account(a)
            .await
            .unwrap()
            .unwrap()
            .exclude_insecure_devices
    );

    let second = "@second:localhost";
    assert_eq!(
        select(&app, &path(b, room), second).await,
        StatusCode::NO_CONTENT
    );
    db.rebuild_room_summaries(a).await.unwrap();
    let reopened = read_app(store().await);
    assert_selection(&reopened, &uri, Some("@bot:Localhost")).await;
    db.set_account_state(a, AccountState::Deactivated)
        .await
        .unwrap();
    assert_eq!(
        select(&app, &uri, "@bot:localhost").await,
        StatusCode::NOT_FOUND
    );
    assert_selection(&app, &uri, Some("@bot:Localhost")).await;
    let logs = logged(async {
        for _ in 0..2 {
            assert_eq!(
                request(&app, "DELETE", &uri, None, Some(&bearer())).await.0,
                StatusCode::NO_CONTENT
            );
            assert_selection(&reopened, &uri, None).await;
        }
    })
    .await;
    assert_eq!(logs.matches("cleared room bridge").count(), 1);
    db.delete_account_row(a).await.unwrap();
    assert_selection(&app, &path(b, room), Some(second)).await;
    db.delete_account_row(b).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_metadata_cannot_select_or_replace_a_bot() {
    let db = store().await;
    let a = account(&db).await;
    let room = "!metadata:localhost";
    let uri = path(a, room);
    let app = read_app(db.clone());
    insert_message(&db, a, room, 1, "message").await;
    db.set_exclude_insecure_devices(a, true).await.unwrap();
    let bot = "@expected:localhost";
    for (ts, expected) in [(2, None), (3, Some(bot))] {
        db.upsert_room_state(&RoomStateUpsert {
            account_id: a,
            room_id: room,
            event_type: "m.bridge",
            state_key: "example",
            event_id: &format!("$metadata-{ts}:localhost"),
            sender: "@other:localhost",
            origin_ts: ts,
            content: Some(json!({"bridgebot": "@other:localhost"})),
        })
        .await
        .unwrap();
        assert_selection(&app, &uri, expected).await;
        if expected.is_none() {
            assert_eq!(select(&app, &uri, bot).await, StatusCode::NO_CONTENT);
        }
    }
    db.upsert_room_state(&RoomStateUpsert {
        account_id: a,
        room_id: room,
        event_type: "m.room.tombstone",
        state_key: "",
        event_id: "$tombstone:localhost",
        sender: "@other:localhost",
        origin_ts: 4,
        content: Some(json!({"replacement_room": "!successor:localhost"})),
    })
    .await
    .unwrap();
    assert_eq!(
        select(&app, &uri, "@new:localhost").await,
        StatusCode::NOT_FOUND
    );
    assert_selection(&app, &uri, Some(bot)).await;
    assert_selection(&app, &path(a, "!successor:localhost"), None).await;
    assert!(
        db.get_account(a)
            .await
            .unwrap()
            .unwrap()
            .exclude_insecure_devices
    );
    db.delete_account_row(a).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_rejects_invalid_or_unauthenticated_changes() {
    let db = store().await;
    let a = account(&db).await;
    let room = "!room:localhost";
    let uri = path(a, room);
    let app = read_app(db.clone());
    insert_message(&db, a, room, 1, "message").await;
    let bot = "@bot:example.org:8448";
    assert_eq!(select(&app, &uri, bot).await, StatusCode::NO_CONTENT);
    for method in ["GET", "PUT", "DELETE"] {
        let body = (method == "PUT").then(|| json!({"bridge_user_id": "@new:localhost"}));
        assert_eq!(
            request(&app, method, &uri, body.clone(), None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, response) =
            request(&app, method, &path(a, "!bad%00room"), body, Some(&bearer())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method}");
        assert_eq!(
            response["error"]["message"], "invalid Matrix room ID",
            "{method}"
        );
    }
    for id in [
        "",
        "bot:localhost",
        "@:localhost",
        "@a:bad host",
        "@a b:localhost",
        "@a\0:localhost",
        &format!("@{}:a", "x".repeat(253)),
    ] {
        assert_eq!(select(&app, &uri, id).await, StatusCode::BAD_REQUEST);
    }
    for body in [
        json!({}),
        json!({"bridge_user_id": null}),
        json!({"bridge_user_id": bot, "enabled": true}),
    ] {
        assert_eq!(
            request(&app, "PUT", &uri, Some(body), Some(&bearer()))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        select(&app, &uri, &"x".repeat(4096)).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_selection(&app, &uri, Some(bot)).await;
    db.delete_account_row(a).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn bridge_cleanup_follows_room_purge_and_account_deletion() {
    let db = store().await;
    let a = account(&db).await;
    let app = read_app(db.clone());
    let bot = "@bot:localhost";
    let room = "!purged:localhost";
    let rejoined = "!rejoined:localhost";
    for id in [room, rejoined] {
        insert_message(&db, a, id, 1, "old").await;
        assert_eq!(
            select(&app, &path(a, id), bot).await,
            StatusCode::NO_CONTENT
        );
        db.queue_room_purge(a, id).await.unwrap();
    }
    insert_message(&db, a, rejoined, 2, "new").await;
    db.purge_room(a, room).await.unwrap();
    db.purge_room(a, rejoined).await.unwrap();
    assert_selection(&app, &path(a, room), None).await;
    assert_selection(&app, &path(a, rejoined), Some(bot)).await;
    db.delete_account_row(a).await.unwrap();
    assert_selection(&app, &path(a, rejoined), None).await;
}
