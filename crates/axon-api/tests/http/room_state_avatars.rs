//! Avatars received only as current room state, outside the event timeline.

use super::*;

#[tokio::test]
#[ignore = "requires Postgres"]
async fn current_joined_room_state_authorizes_avatar_media() {
    let store = store().await;
    let user_id = format!("@state-avatar-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user_id, "https://hs.example.org")
        .await
        .unwrap()
        .account_id;
    let other_account = store
        .upsert_account(
            &format!("@other-avatar-{}:localhost", Uuid::new_v4()),
            "https://hs.example.org",
        )
        .await
        .unwrap();
    let room_id = format!("!state-avatar-{}:localhost", Uuid::new_v4());
    let room_avatar = RoomStateUpsert {
        account_id,
        room_id: &room_id,
        event_type: "m.room.avatar",
        state_key: "",
        event_id: "$room-avatar:localhost",
        sender: "@bob:localhost",
        origin_ts: 1,
        content: Some(json!({
            "url": "mxc://example.org/room-avatar",
            "info": {"mimetype": "video/mp4"}
        })),
    };
    let member_avatar = RoomStateUpsert {
        event_type: "m.room.member",
        state_key: "@bob:localhost",
        event_id: "$member-avatar:localhost",
        content: Some(json!({
            "membership": "join",
            "avatar_url": "mxc://example.org/member-avatar",
            "file": {"url": "mxc://example.org/member-avatar"}
        })),
        ..room_avatar
    };
    store.upsert_room_state(&room_avatar).await.unwrap();
    store.upsert_room_state(&member_avatar).await.unwrap();
    store
        .upsert_room_state(&RoomStateUpsert {
            state_key: "non-singleton",
            event_id: "$wrong-key:localhost",
            content: Some(json!({"url": "mxc://example.org/wrong-key"})),
            ..room_avatar
        })
        .await
        .unwrap();

    let png = b"\x89PNG\r\n\x1a\navatar";
    let proxy = Arc::new(ConfiguredMediaProxy::ok(png));
    let app = media_app(store.clone(), proxy.clone());
    let room_path = format!("/v1/media/{account_id}/example.org/room-avatar");
    let member_path = format!("/v1/media/{account_id}/example.org/member-avatar");
    let room_thumbnail = format!("{room_path}/thumbnail?width=32&height=32");
    let member_thumbnail = format!("{member_path}/thumbnail?width=32&height=32");
    assert_eq!(
        get_media_bytes(&app, &room_path, None).await.0,
        StatusCode::NOT_FOUND,
        "room state alone does not establish the account's membership"
    );

    let mut membership = RoomStateUpsert {
        event_type: "m.room.member",
        state_key: &user_id,
        event_id: "$joined:localhost",
        sender: &user_id,
        origin_ts: 2,
        content: Some(json!({"membership": "join"})),
        ..room_avatar
    };
    store
        .upsert_room_state_for_local_user(&membership, Some(&user_id))
        .await
        .unwrap();
    store
        .upsert_room_state_for_local_user(
            &RoomStateUpsert {
                account_id: other_account.account_id,
                state_key: &other_account.user_id,
                sender: &other_account.user_id,
                content: membership.content.clone(),
                ..membership
            },
            Some(&other_account.user_id),
        )
        .await
        .unwrap();

    for uri in [&room_path, &room_thumbnail, &member_path, &member_thumbnail] {
        let (status, headers, bytes) = get_media_bytes(&app, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(bytes, png);
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let etag = headers["etag"].to_str().unwrap();
        assert_eq!(
            get_media_bytes(&app, uri, Some(etag)).await.0,
            StatusCode::NOT_MODIFIED
        );
    }
    for (avatar, path) in [(&room_avatar, &room_path), (&member_avatar, &member_path)] {
        store
            .upsert_event(&NewEvent {
                account_id,
                room_id: &room_id,
                event_id: avatar.event_id,
                sender: avatar.sender,
                origin_ts: avatar.origin_ts,
                event_type: avatar.event_type,
                content: avatar.content.clone(),
                raw_event: json!({"type": avatar.event_type, "state_key": avatar.state_key, "content": avatar.content}),
                megolm_session_id: None,
                redacts: None,
                relates_to: None,
                decrypted_body_text: None,
            })
            .await
            .unwrap();
        let scope = format!(
            "{path}?room_id={room_id}&event_id={}",
            avatar.event_id.replace('$', "%24")
        );
        assert_eq!(
            get_media_bytes(&app, &scope, Some("*")).await.0,
            StatusCode::NOT_FOUND,
            "a timeline copy of avatar state cannot authorize scoped media"
        );
    }
    for uri in [&room_path, &member_path] {
        let (status, headers, _) = get_media_bytes(&app, uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "image/png");
    }
    for uri in [
        format!(
            "/v1/media/{}/example.org/room-avatar",
            other_account.account_id
        ),
        format!("/v1/media/{account_id}/example.org/wrong-key"),
    ] {
        assert_eq!(
            get_media_bytes(&app, &uri, None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let (status, _, _) = send_request(
        &app,
        "POST",
        &format!("{room_path}/stream-ticket"),
        None,
        Some(&bearer()),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    store
        .set_account_state(account_id, AccountState::Deactivated)
        .await
        .unwrap();
    assert_eq!(
        get_media_bytes(&app, &room_path, Some("*")).await.0,
        StatusCode::NOT_FOUND
    );
    store
        .set_account_state(account_id, AccountState::Active)
        .await
        .unwrap();

    store
        .upsert_room_state_with_redaction(
            &membership,
            Some(&user_id),
            RoomStateRedaction::Redacted { event_id: None },
        )
        .await
        .unwrap();
    assert_eq!(
        get_media_bytes(&app, &member_path, Some("*")).await.0,
        StatusCode::NOT_FOUND
    );
    membership.event_id = "$joined-again:localhost";
    membership.origin_ts = 3;
    store
        .upsert_room_state_for_local_user(&membership, Some(&user_id))
        .await
        .unwrap();

    store
        .upsert_room_state_with_redaction(
            &room_avatar,
            None,
            RoomStateRedaction::Redacted { event_id: None },
        )
        .await
        .unwrap();
    for uri in [&room_path, &room_thumbnail] {
        assert_eq!(
            get_media_bytes(&app, uri, Some("*")).await.0,
            StatusCode::NOT_FOUND,
            "a redacted tuple with retained content cannot authorize a cache hit"
        );
    }

    membership.event_id = "$left:localhost";
    membership.origin_ts = 4;
    membership.content = Some(json!({"membership": "leave"}));
    store
        .upsert_room_state_for_local_user(&membership, Some(&user_id))
        .await
        .unwrap();
    for uri in [&member_path, &member_thumbnail] {
        assert_eq!(
            get_media_bytes(&app, uri, Some("*")).await.0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(proxy.calls().len(), 4);
    assert!(proxy
        .calls()
        .iter()
        .all(|call| call.encrypted_file.is_none()));
    assert_eq!(proxy.thumbnail_calls().len(), 2);

    sqlx_core::query::query("DELETE FROM accounts WHERE account_id IN ($1, $2)")
        .bind(account_id)
        .bind(other_account.account_id)
        .execute(store.pool())
        .await
        .unwrap();
}
