use super::*;

fn event(id: &str, membership: &str) -> Value {
    json!({"type":"m.room.member", "event_id":format!("${id}"),
        "state_key":format!("@{id}:localhost"), "sender":"@admin:localhost",
        "origin_server_ts":42, "content":{"membership":membership,
        "displayname":"Profile", "avatar_url":"mxc://localhost/avatar"}})
}

fn list(chunk: Vec<Value>) -> Reply {
    Reply::Ok(serde_json::to_vec(&json!({"chunk":chunk})).unwrap())
}

#[test]
fn member_limits_include_departures_and_never_accept_partial_results() {
    let mut redacted = event("redacted", "join");
    redacted["unsigned"] = json!({"redacted_because":{}});
    let left = event("left", "leave");
    let kind = DetailKind::Members;
    let DetailOutcome::Members { rows, ttl_ms } =
        interpret(kind, list(vec![redacted, left.clone()]))
    else {
        panic!()
    };
    assert_eq!(ttl_ms, 3_600_000);
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|m| m.display_name.is_none() && m.avatar_url.is_none()));
    assert!(rows[1].sender.is_none());
    assert_eq!(rows[1].membership, "leave");
    assert_eq!(
        label(kind, list(vec![left.clone(), left])),
        "invalid_response"
    );
    assert_eq!(
        label(kind, list(vec![event("a", "join"), json!({})])),
        "invalid_response"
    );
    assert_eq!(label(kind, Reply::Ok(b"{}".to_vec())), "invalid_response");
    assert_eq!(
        label(kind, status(404, Some("M_NOT_FOUND"))),
        "invalid_response"
    );
    let mut chunk = (0..20_000)
        .map(|i| event(&i.to_string(), "leave"))
        .collect::<Vec<_>>();
    assert_eq!(label(kind, list(chunk.clone())), "available");
    chunk.push(event("last", "join"));
    for reply in [list(chunk), Reply::TooLarge] {
        assert_eq!(
            interpret(kind, reply),
            answer("too_large", None, Duration::from_secs(3600))
        );
    }
}

#[test]
fn malformed_profile_fields_do_not_invalidate_membership() {
    let mut alice = event("alice", "join");
    alice["content"]["displayname"] = json!(42);
    let mut bob = event("bob", "invite");
    bob["content"]["avatar_url"] = json!({"url": "mxc://localhost/bad"});
    let mut left = event("left", "leave");
    left["content"]["avatar_url"] = json!([]);
    let mut carol = event("carol", "join");
    carol["content"]["displayname"] = json!("bad\0name");
    carol["content"]["avatar_url"] = Value::Null;
    let mut dave = event("dave", "join");
    dave["content"] = json!({"membership": "join"});

    let kind = DetailKind::Members;
    let DetailOutcome::Members { rows, .. } =
        interpret(kind, list(vec![alice, bob, left, carol, dave]))
    else {
        panic!("unusable profile fields must not discard the snapshot")
    };
    assert_eq!(rows.len(), 5);
    assert!(rows[0].display_name.is_none());
    assert_eq!(
        rows[0].avatar_url.as_deref(),
        Some("mxc://localhost/avatar")
    );
    assert_eq!(rows[1].display_name.as_deref(), Some("Profile"));
    assert!(rows[1].avatar_url.is_none());
    assert_eq!(rows[2].membership, "leave");
    assert!(rows[2..]
        .iter()
        .all(|m| m.display_name.is_none() && m.avatar_url.is_none()));

    let mut bad_id = event("bad", "join");
    bad_id["state_key"] = json!("invalid");
    for invalid in [bad_id, event("bad", "invalid")] {
        assert_eq!(
            label(kind, list(vec![event("ok", "join"), invalid])),
            "invalid_response"
        );
    }
}

#[test]
fn member_queue_coalesces_and_only_evicts_its_own_oldest_observer() {
    let registry = RoomDetailAcquisitions::default();
    let account = Uuid::new_v4();
    let changes = changes();
    let registration = registry.register(account, changes.clone());
    registry.request(account, ROOM, RoomDetailJob::LocalAliases);
    for i in 0..5 {
        let room = format!("!{i}:localhost");
        for _ in 0..2 {
            registry.request(account, &room, RoomDetailJob::Members);
            assert_eq!(
                registry.activity(account, &room, RoomDetailJob::Members),
                JobActivity::Queued
            );
        }
    }
    assert_eq!(registration.lanes.members.depth(), 4);
    assert_eq!(registration.lanes.details.depth(), 1);
    assert_eq!(
        registry.activity(account, "!0:localhost", RoomDetailJob::Members),
        JobActivity::Idle
    );
    let pending = changes.take_pending();
    assert_eq!(pending.len(), 1);
    assert!(pending["!0:localhost"].contains(&RoomDetailSource::Members));
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn hung_members_do_not_block_other_details_and_cancel_with_the_account() {
    let f = fixture().await;
    let registry = RoomDetailAcquisitions::default();
    let reg = registry.register(f.account_id, f.changes.clone());
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    *f.script.during_request.lock().unwrap() = Some(Box::new(move || {
        Box::pin(async move {
            signal.notify_one();
            std::future::pending().await
        })
    }));
    let handles = reg.start(f.script.clone(), f.store.clone(), f.changes.clone(), cancel);
    let job = RoomDetailJob::Members;
    registry.request(f.account_id, ROOM, job);
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    assert_eq!(
        registry.activity(f.account_id, ROOM, job),
        JobActivity::Running
    );
    registry.request(f.account_id, ROOM, job);
    assert_eq!(reg.lanes.members.depth(), 0);
    for other in [
        RoomDetailJob::LocalAliases,
        RoomDetailJob::DirectoryVisibility,
        RoomDetailJob::Absence,
    ] {
        registry.request(f.account_id, ROOM, other);
    }
    tokio::time::timeout(Duration::from_secs(8), async {
        while f.rows(DetailKind::Absence).await.len() < 7 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.rows(DetailKind::LocalAliases).await.len(), 1);
    assert_eq!(f.rows(DetailKind::DirectoryVisibility).await.len(), 1);
    drop(guard);
    for handle in handles {
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .unwrap()
            .unwrap();
    }
    drop(reg);
    assert!(f.frames().contains(&RoomDetailSource::Members));
    assert!(f.rows(DetailKind::Members).await.is_empty());
}

async fn expire(f: &Fixture) {
    sqlx_core::query::query("UPDATE room_detail_acquisitions SET expires_at = 0, next_attempt_at = NULL WHERE account_id = $1")
        .bind(f.account_id).execute(f.store.pool()).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_refresh_notifies_observers_and_respects_failure_deadlines() {
    let mut f = fixture().await;
    let path = format!("rooms/{ROOM}/members");
    let job = RoomDetailJob::Members;
    // A malformed profile on a departed user must not put the whole room
    // into failure backoff or cause a second download before expiry.
    let mut left = event("bob", "leave");
    left["content"]["displayname"] = json!({"invalid": true});
    let reply = list(vec![event("alice", "join"), left]);
    f.script.reply(path.clone(), reply.clone());
    f.run(job, false).await;
    assert_eq!(f.script.take_calls(), std::slice::from_ref(&path));
    assert_eq!(f.frames(), [RoomDetailSource::Members]);
    let snapshot = &f.rows(DetailKind::Members).await[0];
    assert_eq!(snapshot.value_status.as_deref(), Some("available"));
    assert!(snapshot.failure.is_none());
    assert!(snapshot.next_attempt_at.is_none());
    f.run(job, false).await;
    assert!(f.script.take_calls().is_empty());
    for observed in [false, true] {
        expire(&f).await;
        f.run(job, observed).await;
        assert_eq!(f.script.take_calls(), std::slice::from_ref(&path));
        assert_eq!(f.frames().contains(&RoomDetailSource::Members), observed);
    }
    for (status, category, minimum) in [
        (401, "unauthorized", 60_000),
        (429, "rate_limited", 240_000),
    ] {
        expire(&f).await;
        f.script.reply(
            path.clone(),
            Reply::Status {
                status,
                errcode: None,
                retry_after_ms: (status == 429).then_some(minimum),
            },
        );
        let start = chrono::Utc::now().timestamp_millis();
        f.run(job, true).await;
        let row = &f.rows(DetailKind::Members).await[0];
        assert_eq!(row.failure.as_deref(), Some(category));
        assert!(row.next_attempt_at.unwrap() >= start + minimum);
        assert!(!row.due);
        assert_eq!(
            f.store
                .member_listing(f.account_id, ROOM)
                .await
                .unwrap()
                .members
                .len(),
            2
        );
        f.run(job, false).await;
        assert_eq!(f.script.take_calls(), std::slice::from_ref(&path));
        expire(&f).await;
        f.script.reply(path.clone(), reply.clone());
        f.run(job, true).await;
        assert!(f.rows(DetailKind::Members).await[0].failure.is_none());
        f.script.take_calls();
    }
}

#[tokio::test]
async fn membership_request_bounds_the_stream_and_uses_its_own_deadline() {
    let (address, _) = mock_homeserver().await;
    let hs = Homeserver::new(sdk_client(address).await, HomeserverGate::for_test()).unwrap();
    let request = Get::members(&["rooms", "!big:localhost", "members"]);
    assert!(request.query.is_empty());
    assert_eq!(request.body_limit, Some(10 * 1024 * 1024));
    assert_eq!(hs.get(request, &|| {}).await, Reply::TooLarge);
    tokio::time::pause();
    let start = Instant::now();
    assert_eq!(
        hs.get(Get::members(&["hang"]), &|| {}).await,
        Reply::Failed(NoAnswer::Timeout)
    );
    assert_eq!(start.elapsed().as_secs(), 30);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rejoining_during_a_member_fetch_discards_the_answer_and_releases_the_observer() {
    let mut f = fixture().await;
    let path = format!("rooms/{ROOM}/members");
    f.script
        .reply(path.clone(), list(vec![event("alice", "join")]));
    leave_and_rejoin_during_request(&f);
    f.run(RoomDetailJob::Members, true).await;
    assert_eq!(f.script.take_calls(), [path]);
    assert_eq!(f.frames(), [RoomDetailSource::Members]);
    assert!(f.rows(DetailKind::Members).await.is_empty());
    let data = f.store.member_listing(f.account_id, ROOM).await.unwrap();
    assert!(data.eligible);
    assert_eq!(data.members.len(), 1);
}
