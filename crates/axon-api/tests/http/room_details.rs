//! `GET …/metadata` absence fields and `GET …/homeserver_details` (ADR 0126):
//! reads return the cache at once and schedule only due, eligible jobs.
use super::*;
use axon_api::RoomDetailAcquirer;
use axon_core::{JobActivity, RoomDetailJob};
use axon_store::{DetailKind, DetailOutcome};

/// Records requests; a requested job reads as queued.
#[derive(Default)]
struct RecordingAcquirer(Mutex<Vec<(Uuid, String, RoomDetailJob)>>);

impl RecordingAcquirer {
    fn take_requests(&self) -> Vec<(String, RoomDetailJob)> {
        std::mem::take(&mut *self.0.lock().unwrap())
            .into_iter()
            .map(|(_, room, job)| (room, job))
            .collect()
    }

    fn take(&self) -> Vec<RoomDetailJob> {
        std::mem::take(&mut *self.0.lock().unwrap())
            .into_iter()
            .map(|(_, _, job)| job)
            .collect()
    }
}

impl RoomDetailAcquirer for RecordingAcquirer {
    fn request(&self, account_id: Uuid, room_id: &str, job: RoomDetailJob) {
        self.0
            .lock()
            .unwrap()
            .push((account_id, room_id.to_owned(), job));
    }

    fn activity(&self, account_id: Uuid, room_id: &str, job: RoomDetailJob) -> JobActivity {
        let requested = self
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|(a, r, j)| *a == account_id && r == room_id && *j == job);
        if requested {
            JobActivity::Queued
        } else {
            JobActivity::Idle
        }
    }
}

struct Joined {
    store: Store,
    account_id: Uuid,
    room_id: String,
    acquirer: Arc<RecordingAcquirer>,
    app: axum::Router,
}

async fn joined_room() -> Joined {
    let store = store().await;
    let user = format!("@details-{}:localhost", Uuid::new_v4());
    let account_id = store
        .upsert_account(&user, "https://hs.example.org")
        .await
        .unwrap()
        .account_id;
    let room_id = format!("!details-{}:localhost", Uuid::new_v4());
    sqlx_core::query::query("INSERT INTO room_summaries (account_id, room_id, last_activity_ts, last_event_id, last_event_row_id, last_activity_is_content) VALUES ($1, $2, 1, '$fixture', 1, false)")
        .bind(account_id).bind(&room_id).execute(store.pool()).await.unwrap();
    for (event_type, state_key, content) in [
        (
            "m.room.member",
            user.as_str(),
            json!({"membership": "join"}),
        ),
        ("m.room.create", "", json!({"room_version": "12"})),
    ] {
        store
            .upsert_room_state_for_local_user(
                &RoomStateUpsert {
                    account_id,
                    room_id: &room_id,
                    event_type,
                    state_key,
                    event_id: &format!("${}", Uuid::new_v4()),
                    sender: &user,
                    origin_ts: 1,
                    content: Some(content),
                },
                Some(&user),
            )
            .await
            .unwrap();
    }
    let acquirer = Arc::new(RecordingAcquirer::default());
    let app = axon_api::router(
        read_state(store.clone())
            .with_room_detail_acquisition(acquirer.clone() as Arc<dyn RoomDetailAcquirer>),
    );
    Joined {
        store,
        account_id,
        room_id,
        acquirer,
        app,
    }
}

const SNAPSHOTS: [(&str, &str); 8] = [
    ("aliases", "m.room.canonical_alias"),
    ("creation", "m.room.create"),
    ("join_rules", "m.room.join_rules"),
    ("encryption", "m.room.encryption"),
    ("power_levels", "m.room.power_levels"),
    ("server_acl", "m.room.server_acl"),
    ("history_visibility", "m.room.history_visibility"),
    ("guest_access", "m.room.guest_access"),
];

#[tokio::test]
#[ignore = "requires Postgres"]
async fn metadata_reads_schedule_absence_confirmation_and_report_it() {
    let f = joined_room().await;
    let path = format!("/v1/accounts/{}/rooms/{}/metadata", f.account_id, f.room_id);
    let (status, body) = get(&f.app, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.acquirer.take(),
        [RoomDetailJob::Absence],
        "one job per read"
    );
    let data = &body["data"];
    for (key, _) in SNAPSHOTS {
        if key == "creation" {
            assert_eq!(data[key]["status"], "available");
            assert_eq!(data[key]["absence_confirmed_at"], Value::Null);
            assert_eq!(
                data[key]["absence_check"],
                Value::Null,
                "a tuple is never confirmed"
            );
        } else {
            assert_eq!(data[key]["status"], "unknown");
            assert_eq!(data[key]["absence_confirmed_at"], Value::Null);
            assert_eq!(
                data[key]["absence_check"],
                json!({"state": "queued", "failure": null, "next_attempt_at": null})
            );
        }
    }

    // Confirm every missing type; one fails and backs off.
    let epoch = f
        .store
        .joined_epoch(f.account_id, &f.room_id)
        .await
        .unwrap()
        .unwrap();
    for (_, state_type) in SNAPSHOTS.iter().filter(|(key, _)| *key != "creation") {
        let outcome = if *state_type == "m.room.server_acl" {
            DetailOutcome::Failure {
                category: "timeout",
                retry_after_ms: None,
                min_backoff_ms: 60_000,
                max_backoff_ms: 1_800_000,
            }
        } else {
            DetailOutcome::Answer {
                status: "absent",
                value: None,
                ttl_ms: 86_400_000,
            }
        };
        f.store
            .record_room_detail(
                f.account_id,
                &f.room_id,
                epoch,
                DetailKind::Absence,
                state_type,
                &outcome,
            )
            .await
            .unwrap();
    }
    let (_, body) = get(&f.app, &path).await;
    assert!(
        f.acquirer.take().is_empty(),
        "nothing is due, so nothing is asked"
    );
    let data = &body["data"];
    assert!(data["encryption"]["absence_confirmed_at"].as_i64().unwrap() > 0);
    assert_eq!(
        data["encryption"]["status"], "unknown",
        "the status enum is unchanged"
    );
    assert_eq!(
        data["encryption"]["absence_check"],
        json!({"state": "idle", "failure": null, "next_attempt_at": null})
    );
    assert_eq!(data["server_acl"]["absence_confirmed_at"], Value::Null);
    assert_eq!(data["server_acl"]["absence_check"]["state"], "idle");
    assert_eq!(data["server_acl"]["absence_check"]["failure"], "timeout");
    assert!(data["server_acl"]["absence_check"]["next_attempt_at"]
        .as_i64()
        .is_some());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn reads_of_unjoined_and_unknown_rooms_schedule_nothing() {
    let f = joined_room().await;
    let room = format!("!unknown-{}:localhost", Uuid::new_v4());
    {
        for read in ["metadata", "homeserver_details"] {
            let (status, body) = get(
                &f.app,
                &format!("/v1/accounts/{}/rooms/{room}/{read}", f.account_id),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            if read == "metadata" {
                assert_eq!(body["data"]["encryption"]["absence_check"], Value::Null);
            } else {
                assert_eq!(body["data"]["local_aliases"]["status"], "unknown");
                assert_eq!(body["data"]["local_aliases"]["refresh"]["state"], "idle");
            }
        }
    }
    // A room the account left is not acquired either.
    let user: (String,) =
        sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    f.store
        .upsert_room_state_for_local_user(
            &RoomStateUpsert {
                account_id: f.account_id,
                room_id: &f.room_id,
                event_type: "m.room.member",
                state_key: &user.0,
                event_id: "$leave",
                sender: &user.0,
                origin_ts: 2,
                content: Some(json!({"membership": "leave"})),
            },
            Some(&user.0),
        )
        .await
        .unwrap();
    for read in ["metadata", "homeserver_details"] {
        get(
            &f.app,
            &format!("/v1/accounts/{}/rooms/{}/{read}", f.account_id, f.room_id),
        )
        .await;
    }
    assert!(f.acquirer.take().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn homeserver_details_read_from_cache_and_refresh_when_due() {
    let f = joined_room().await;
    let path = format!(
        "/v1/accounts/{}/rooms/{}/homeserver_details",
        f.account_id, f.room_id
    );
    let (status, body) = get(&f.app, &path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.acquirer.take(),
        [
            RoomDetailJob::LocalAliases,
            RoomDetailJob::DirectoryVisibility
        ]
    );
    let unknown = json!({
        "status": "unknown", "fetched_at": null, "expires_at": null,
        "refresh": {"state": "queued", "failure": null, "next_attempt_at": null}
    });
    let mut aliases = unknown.clone();
    aliases["aliases"] = Value::Null;
    let mut visibility = unknown;
    visibility["visibility"] = Value::Null;
    assert_eq!(
        body["data"],
        json!({"local_aliases": aliases, "directory_visibility": visibility})
    );

    let epoch = f
        .store
        .joined_epoch(f.account_id, &f.room_id)
        .await
        .unwrap()
        .unwrap();
    for (kind, status, value) in [
        (
            DetailKind::LocalAliases,
            "partial",
            Some(json!(["#a:localhost"])),
        ),
        (
            DetailKind::DirectoryVisibility,
            "available",
            Some(json!({"visibility": "private"})),
        ),
    ] {
        f.store
            .record_room_detail(
                f.account_id,
                &f.room_id,
                epoch,
                kind,
                "",
                &DetailOutcome::Answer {
                    status,
                    value,
                    ttl_ms: 900_000,
                },
            )
            .await
            .unwrap();
    }
    let (_, body) = get(&f.app, &path).await;
    assert!(f.acquirer.take().is_empty(), "fresh details are pure reads");
    let data = &body["data"];
    assert_eq!(data["local_aliases"]["status"], "partial");
    assert_eq!(data["local_aliases"]["aliases"], json!(["#a:localhost"]));
    assert_eq!(data["directory_visibility"]["visibility"], "private");
    let fetched = data["directory_visibility"]["fetched_at"].as_i64().unwrap();
    assert_eq!(
        data["directory_visibility"]["expires_at"].as_i64().unwrap(),
        fetched + 900_000
    );
    assert_eq!(data["directory_visibility"]["refresh"]["state"], "idle");

    // Stale values stay visible while their refresh is queued.
    sqlx_core::query::query(
        "UPDATE room_detail_acquisitions SET expires_at = 0 WHERE account_id = $1",
    )
    .bind(f.account_id)
    .execute(f.store.pool())
    .await
    .unwrap();
    let (_, body) = get(&f.app, &path).await;
    assert_eq!(f.acquirer.take().len(), 2);
    assert_eq!(
        body["data"]["local_aliases"]["aliases"],
        json!(["#a:localhost"])
    );
    assert_eq!(body["data"]["local_aliases"]["refresh"]["state"], "queued");
}

// ---------------------------------------------------------------------------
// `GET …/space/hierarchy` discovery (ADR 0128 step 3)
// ---------------------------------------------------------------------------

impl Joined {
    async fn state(&self, room_id: &str, event_type: &str, state_key: &str, content: Value) {
        let user: (String,) =
            sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
                .bind(self.account_id)
                .fetch_one(self.store.pool())
                .await
                .unwrap();
        self.store
            .upsert_room_state_for_local_user(
                &RoomStateUpsert {
                    account_id: self.account_id,
                    room_id,
                    event_type,
                    state_key,
                    event_id: &format!("${}", Uuid::new_v4()),
                    sender: &user.0,
                    origin_ts: 1,
                    content: Some(content),
                },
                Some(&user.0),
            )
            .await
            .unwrap();
    }

    fn hierarchy(&self, space_id: &str, enrich: bool) -> String {
        format!(
            "/v1/accounts/{}/rooms/{space_id}/space/hierarchy?enrich={enrich}",
            self.account_id
        )
    }

    async fn sql(&self, sql: &str) {
        sqlx_core::query::query(sql)
            .bind(self.account_id)
            .bind(&self.room_id)
            .execute(self.store.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn only_an_enrich_read_of_a_joined_space_schedules_a_crawl() {
    let f = joined_room().await;
    f.state(
        &f.room_id,
        "m.space.child",
        "!child:localhost",
        json!({"via": ["localhost"]}),
    )
    .await;

    let (status, body) = get(&f.app, &f.hierarchy(&f.room_id, false)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(f.acquirer.take().is_empty(), "a plain read is pure");
    assert_eq!(
        body["data"]["discovery"],
        json!({
            "state": "idle", "outcome": null, "pages": 0, "page_limit": null,
            "rooms_cached": 0, "started_at": null, "completed_at": null,
            "expires_at": null, "support": "unknown", "failure": null,
            "next_attempt_at": null,
        })
    );
    assert_eq!(body["data"]["children"][0]["discovered"], Value::Null);

    let (_, body) = get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(body["data"]["discovery"]["state"], "queued");
    // Polling while the crawl is queued asks the worker nothing more.
    let (_, body) = get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(body["data"]["discovery"]["state"], "queued");
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Hierarchy]);

    // A space the account has not joined is never crawled.
    let (status, body) = get(&f.app, &f.hierarchy("!elsewhere:localhost", true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(f.acquirer.take().is_empty());
    assert_eq!(body["data"]["discovery"]["state"], "idle");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_fresh_or_backed_off_crawl_schedules_nothing() {
    let f = joined_room().await;
    f.state(
        &f.room_id,
        "m.space.child",
        "!child:localhost",
        json!({"via": ["localhost"]}),
    )
    .await;
    let now = chrono::Utc::now().timestamp_millis();
    f.sql(&format!(
        "INSERT INTO space_discovery (account_id, space_id, generation, outcome, pages, \
             page_limit, rooms_cached, started_at, completed_at, expires_at, support) \
         VALUES ($1, $2, 3, 'complete', 2, 25, 70, {now}, {now}, {}, 'supported')",
        now + 3_600_000
    ))
    .await;
    let (_, body) = get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert!(f.acquirer.take().is_empty(), "fresh until expires_at");
    assert_eq!(
        body["data"]["discovery"],
        json!({
            "state": "idle", "outcome": "complete", "pages": 2, "page_limit": 25,
            "rooms_cached": 70, "started_at": now, "completed_at": now,
            "expires_at": now + 3_600_000, "support": "supported", "failure": null,
            "next_attempt_at": null,
        })
    );

    f.sql("UPDATE space_discovery SET expires_at = 1 WHERE account_id = $1 AND space_id = $2")
        .await;
    get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Hierarchy], "expired");

    f.sql(&format!(
        "UPDATE space_discovery SET outcome = 'failed', completed_at = NULL, cursor = 't9', \
             failure = 'rate_limited', failures = 2, next_attempt_at = {} \
         WHERE account_id = $1 AND space_id = $2",
        now + 60_000
    ))
    .await;
    let (_, body) = get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert!(f.acquirer.take().is_empty(), "backing off");
    assert_eq!(body["data"]["discovery"]["failure"], "rate_limited");
    assert_eq!(body["data"]["discovery"]["next_attempt_at"], now + 60_000);

    // An unfinished crawl out of backoff resumes on the next enrich read.
    f.sql("UPDATE space_discovery SET next_attempt_at = 1 WHERE account_id = $1 AND space_id = $2")
        .await;
    get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Hierarchy]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn unjoined_children_carry_discovered_summaries_and_joined_ones_never_do() {
    let f = joined_room().await;
    for child in [
        "!a:localhost",
        "!b:localhost",
        "!c:localhost",
        "!d:localhost",
    ] {
        f.state(
            &f.room_id,
            "m.space.child",
            child,
            json!({"via": ["localhost"]}),
        )
        .await;
    }
    f.sql(
        r#"INSERT INTO room_discovery (account_id, room_id, status, source, summary, withheld,
               observed_at, expires_at) VALUES
           ($1, '!a:localhost', 'available', 'hierarchy',
            '{"name": "A", "num_joined_members": 4, "world_readable": false}', '{topic}', 10, 20),
           ($1, '!b:localhost', 'not_returned', 'hierarchy', NULL, '{}', 11, 21),
           ($1, '!c:localhost', 'available', 'hierarchy', '{"name": "C"}', '{}', 12, 22)"#,
    )
    .await;
    // The account joins c after a crawl cached it: synced state wins, and a
    // raced row would still be withheld.
    f.state(
        "!c:localhost",
        "m.room.member",
        &{
            let user: (String,) =
                sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
                    .bind(f.account_id)
                    .fetch_one(f.store.pool())
                    .await
                    .unwrap();
            user.0
        },
        json!({"membership": "join"}),
    )
    .await;
    f.sql(
        r#"INSERT INTO room_discovery (account_id, room_id, status, source, summary,
               observed_at, expires_at)
           VALUES ($1, '!c:localhost', 'available', 'hierarchy', '{"name": "raced"}', 13, 23)"#,
    )
    .await;

    let (status, body) = get(&f.app, &f.hierarchy(&f.room_id, false)).await;
    assert_eq!(status, StatusCode::OK);
    let children = body["data"]["children"].as_array().unwrap();
    let by_id = |id: &str| {
        children
            .iter()
            .find(|c| c["room_id"] == id)
            .unwrap_or_else(|| panic!("{id}"))
            .clone()
    };
    assert_eq!(
        by_id("!a:localhost")["discovered"],
        json!({
            "status": "available", "source": "hierarchy", "observed_at": 10, "expires_at": 20,
            "withheld": ["topic"], "name": "A", "topic": null, "avatar_url": null,
            "canonical_alias": null, "num_joined_members": 4, "join_rule": null,
            "room_type": null, "world_readable": false, "guest_can_join": null,
            "encryption": null, "room_version": null,
        }),
        "a missing encryption field reads as unknown"
    );
    assert_eq!(by_id("!a:localhost")["name"], Value::Null, "never merged");
    let b = by_id("!b:localhost");
    assert_eq!(b["discovered"]["status"], "not_returned");
    assert_eq!(b["discovered"]["name"], Value::Null);
    assert_eq!(by_id("!c:localhost")["joined"], true);
    assert_eq!(by_id("!c:localhost")["discovered"], Value::Null);
    assert_eq!(by_id("!d:localhost")["discovered"], Value::Null);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_space_whose_children_are_all_joined_is_not_crawled() {
    let f = joined_room().await;
    let user: (String,) =
        sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    // No children at all: nothing to discover.
    get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert!(f.acquirer.take().is_empty());

    // Every linked child joined, as in a bridge's portal space.
    for child in ["!portal-a:localhost", "!portal-b:localhost"] {
        f.state(
            &f.room_id,
            "m.space.child",
            child,
            json!({"via": ["localhost"]}),
        )
        .await;
        f.state(
            child,
            "m.room.member",
            &user.0,
            json!({"membership": "join"}),
        )
        .await;
    }
    // A removed link (empty content) does not count either.
    f.state(&f.room_id, "m.space.child", "!removed:localhost", json!({}))
        .await;
    let (status, _) = get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(f.acquirer.take().is_empty(), "nothing to discover");

    // One unjoined child is enough.
    f.state(
        &f.room_id,
        "m.space.child",
        "!new:localhost",
        json!({"via": ["localhost"]}),
    )
    .await;
    get(&f.app, &f.hierarchy(&f.room_id, true)).await;
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Hierarchy]);
}

// ---------------------------------------------------------------------------
// GET …/discovery (ADR 0128 step 4)
// ---------------------------------------------------------------------------

const CHILD: &str = "!summary-child:localhost";

impl Joined {
    fn discovery(&self, room_id: &str) -> String {
        format!("/v1/accounts/{}/rooms/{room_id}/discovery", self.account_id)
    }

    async fn link_child(&self) {
        self.state(
            &self.room_id,
            "m.space.child",
            CHILD,
            json!({"via": ["localhost"]}),
        )
        .await;
    }

    /// Run `sql` with `$1` the account and `$2` the child.
    async fn child_sql(&self, sql: &str) {
        sqlx_core::query::query(sql)
            .bind(self.account_id)
            .bind(CHILD)
            .execute(self.store.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_discovery_read_schedules_a_summary_only_for_a_linked_unjoined_room() {
    let f = joined_room().await;
    // Before any link, the child qualifies for nothing.
    let (status, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(f.acquirer.take().is_empty());
    assert_eq!(
        body["data"],
        json!({
            "room_id": CHILD, "eligible": false, "discovered": null, "support": "unknown",
            "refresh": {"state": "idle", "failure": null, "next_attempt_at": null},
        })
    );

    f.link_child().await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(body["data"]["eligible"], true);
    assert_eq!(body["data"]["refresh"]["state"], "queued");
    // Polling while it is queued asks the worker nothing more.
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(body["data"]["refresh"]["state"], "queued");
    assert_eq!(
        f.acquirer.take_requests(),
        [(CHILD.to_owned(), RoomDetailJob::Summary)]
    );

    // The joined space itself, an unknown room, and a malformed id ask nothing.
    for room in [f.room_id.as_str(), "!unknown:localhost"] {
        let (status, body) = get(&f.app, &f.discovery(room)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["eligible"], false, "{room}");
    }
    let (status, _) = get(&f.app, &f.discovery("%00")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(f.acquirer.take().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_cached_summary_is_served_until_it_expires_or_its_backoff_ends() {
    let f = joined_room().await;
    f.link_child().await;
    let now = chrono::Utc::now().timestamp_millis();
    f.child_sql(&format!(
        "INSERT INTO room_discovery (account_id, room_id, status, source, summary, withheld, \
             observed_at, expires_at) \
         VALUES ($1, $2, 'available', 'summary', \
             '{{\"name\": \"Child\", \"num_joined_members\": 4}}', '{{topic}}', {now}, {})",
        now + 3_600_000
    ))
    .await;
    f.child_sql(
        "INSERT INTO room_discovery_refresh (account_id, room_id, support) \
         VALUES ($1, $2, 'supported')",
    )
    .await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert!(f.acquirer.take().is_empty(), "fresh until expires_at");
    let discovered = &body["data"]["discovered"];
    assert_eq!(
        (
            &discovered["status"],
            &discovered["source"],
            &discovered["name"],
            &discovered["num_joined_members"],
            &discovered["withheld"],
            &discovered["encryption"],
        ),
        (
            &json!("available"),
            &json!("summary"),
            &json!("Child"),
            &json!(4),
            &json!(["topic"]),
            &Value::Null
        )
    );
    assert_eq!(body["data"]["support"], "supported");
    assert_eq!(body["data"]["refresh"]["state"], "idle");

    f.child_sql("UPDATE room_discovery SET expires_at = 1 WHERE account_id = $1 AND room_id = $2")
        .await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Summary], "expired");
    assert_eq!(
        body["data"]["discovered"]["name"], "Child",
        "a stale summary stays visible"
    );

    // A failed refresh backs off and reports why.
    f.child_sql(&format!(
        "UPDATE room_discovery_refresh SET failure = 'timeout', failures = 1, \
             next_attempt_at = {} WHERE account_id = $1 AND room_id = $2",
        now + 60_000
    ))
    .await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert!(f.acquirer.take().is_empty(), "backing off");
    assert_eq!(
        body["data"]["refresh"],
        json!({"state": "idle", "failure": "timeout", "next_attempt_at": now + 60_000})
    );

    // Joined, the room's synced state is authoritative: no discovered data.
    let user: (String,) =
        sqlx_core::query_as::query_as("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    f.state(
        CHILD,
        "m.room.member",
        &user.0,
        json!({"membership": "join"}),
    )
    .await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(body["data"]["eligible"], false);
    assert_eq!(body["data"]["discovered"], Value::Null);
    assert!(f.acquirer.take().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unsupported_summary_endpoint_falls_back_to_a_crawl_of_a_linking_space() {
    let f = joined_room().await;
    f.link_child().await;
    let now = chrono::Utc::now().timestamp_millis();
    f.child_sql(&format!(
        "INSERT INTO room_discovery_refresh (account_id, room_id, support, next_attempt_at) \
         VALUES ($1, $2, 'unsupported', {})",
        now + 86_400_000
    ))
    .await;
    let (_, body) = get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(body["data"]["support"], "unsupported");
    assert_eq!(body["data"]["refresh"]["state"], "idle");
    assert_eq!(body["data"]["refresh"]["next_attempt_at"], now + 86_400_000);
    assert_eq!(
        f.acquirer.take_requests(),
        [(f.room_id.clone(), RoomDetailJob::Hierarchy)],
        "a crawl of the linking space, not a summary"
    );

    // A fresh crawl of the only linking space leaves nothing to schedule.
    f.sql(&format!(
        "INSERT INTO space_discovery (account_id, space_id, generation, outcome, page_limit, \
             started_at, completed_at, expires_at, support) \
         VALUES ($1, $2, 1, 'complete', 50, {now}, {now}, {}, 'supported')",
        now + 3_600_000
    ))
    .await;
    get(&f.app, &f.discovery(CHILD)).await;
    assert!(f.acquirer.take().is_empty());

    // Once the answer expires, the endpoint is checked again.
    f.child_sql(
        "UPDATE room_discovery_refresh SET next_attempt_at = 1 \
         WHERE account_id = $1 AND room_id = $2",
    )
    .await;
    get(&f.app, &f.discovery(CHILD)).await;
    assert_eq!(f.acquirer.take(), [RoomDetailJob::Summary]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn room_info_and_account_actions_share_the_identity_warning_contract() {
    use axon_api::{ApiError, RoomIdentityService};
    use axon_core::{IdentityChangeKind, RoomIdentityChange};

    struct IdentityFixture {
        account_id: Uuid,
        room_id: String,
        calls: Mutex<Vec<(String, String, IdentityChangeKind)>>,
    }

    #[async_trait]
    impl RoomIdentityService for IdentityFixture {
        async fn warnings(
            &self,
            account_id: Uuid,
            room_id: &str,
        ) -> Option<Vec<RoomIdentityChange>> {
            (account_id == self.account_id && room_id == self.room_id).then(|| {
                vec![RoomIdentityChange {
                    user_id: "@peer:localhost".to_owned(),
                    kind: IdentityChangeKind::PinViolation,
                    fingerprint: "a".repeat(64),
                }]
            })
        }

        async fn resolve(
            &self,
            account_id: Uuid,
            user_id: &str,
            fingerprint: &str,
            kind: IdentityChangeKind,
        ) -> Result<(), ApiError> {
            assert_eq!(account_id, self.account_id);
            self.calls
                .lock()
                .unwrap()
                .push((user_id.to_owned(), fingerprint.to_owned(), kind));
            Ok(())
        }
    }

    let f = joined_room().await;
    let service = Arc::new(IdentityFixture {
        account_id: f.account_id,
        room_id: f.room_id.clone(),
        calls: Mutex::new(Vec::new()),
    });
    let app = axon_api::router(read_state(f.store.clone()).with_room_identity(service.clone()));
    let info = format!("/v1/accounts/{}/rooms/{}/info", f.account_id, f.room_id);
    let (status, body) = get(&app, &info).await;
    assert_eq!(status, StatusCode::OK);
    let fingerprint = "a".repeat(64);
    assert_eq!(
        body["data"]["identity_changes"],
        json!([{
            "user_id": "@peer:localhost", "kind": "pin_violation", "fingerprint": fingerprint
        }])
    );
    let (_, unknown) = get(
        &app,
        &format!(
            "/v1/accounts/{}/rooms/!unknown:localhost/info",
            f.account_id
        ),
    )
    .await;
    assert_eq!(unknown["data"]["identity_changes"], Value::Null);

    let unavailable = axon_api::router(read_state(f.store.clone()));
    for action in ["accept", "withdraw_verification"] {
        let path = format!(
            "/v1/accounts/{}/users/%40peer%3Alocalhost/identity/{action}",
            f.account_id
        );
        let input = json!({"fingerprint": fingerprint});
        let (status, _) = request(&app, "POST", &path, Some(input.clone()), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, error) = request(
            &unavailable,
            "POST",
            &path,
            Some(input.clone()),
            Some(&bearer()),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error["error"]["code"], "service_unavailable");
        let (status, _) = request(&app, "POST", &path, Some(input), Some(&bearer())).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert_eq!(
        *service.calls.lock().unwrap(),
        [
            (
                "@peer:localhost".to_owned(),
                fingerprint.clone(),
                IdentityChangeKind::PinViolation
            ),
            (
                "@peer:localhost".to_owned(),
                fingerprint,
                IdentityChangeKind::VerificationViolation
            ),
        ]
    );
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn joined_space_graph_pages_edges_and_revalidates_parent_claims() {
    let f = joined_room().await;
    let user: String =
        sqlx_core::query_scalar::query_scalar("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    let root = "!a-root:localhost";
    let branch = "!b-branch:localhost";
    let peer = "!c-peer:localhost";
    let leaf = f.room_id.as_str();
    for space in [root, branch, peer] {
        sqlx_core::query::query(
            "INSERT INTO room_summaries
             (account_id, room_id, last_activity_ts, last_event_id, last_event_row_id, last_activity_is_content)
             VALUES ($1, $2, 1, '$fixture', 1, false)",
        )
        .bind(f.account_id)
        .bind(space)
        .execute(f.store.pool())
        .await
        .unwrap();
        f.state(
            space,
            "m.room.create",
            "",
            json!({"room_version":"11","type":"m.space"}),
        )
        .await;
        f.state(space, "m.room.member", &user, json!({"membership":"join"}))
            .await;
    }
    for (parent, child) in [(root, branch), (branch, root), (branch, leaf), (peer, leaf)] {
        f.state(
            parent,
            "m.space.child",
            child,
            json!({"via":["localhost"],"order":"A"}),
        )
        .await;
    }
    f.state(root, "m.space.child", peer, json!({"via":[]}))
        .await;
    f.state(
        root,
        "m.space.child",
        "!unjoined:localhost",
        json!({"via":["localhost"]}),
    )
    .await;
    f.state(leaf, "m.space.child", peer, json!({"via":["localhost"]}))
        .await;
    for parent in [root, branch] {
        f.state(
            leaf,
            "m.space.parent",
            parent,
            json!({"via":["localhost"],"canonical":true}),
        )
        .await;
    }
    let path = format!("/v1/accounts/{}/spaces/graph", f.account_id);
    let (status, body) = get(&f.app, &format!("{path}?limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["links"].as_array().unwrap().len(), 2);
    let cursor = body["data"]["next_cursor"].as_str().unwrap();
    let other = joined_room().await;
    let other_path = format!("/v1/accounts/{}/spaces/graph", other.account_id);
    let (status, empty) = get(&f.app, &other_path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["data"]["links"], json!([]));
    let (status, _) = get(&f.app, &format!("{other_path}?cursor={cursor}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, next) = get(&f.app, &format!("{path}?limit=2&cursor={cursor}")).await;
    assert_eq!(next["data"]["links"].as_array().unwrap().len(), 2);
    assert_ne!(next["data"]["links"][0], next["data"]["links"][1]);
    let cursor = next["data"]["next_cursor"].as_str().unwrap();
    let (_, last) = get(&f.app, &format!("{path}?limit=2&cursor={cursor}")).await;
    assert_eq!(last["data"]["links"].as_array().unwrap().len(), 2);
    assert!(last["data"]["next_cursor"].is_null());
    let (_, all) = get(&f.app, &path).await;
    assert_eq!(
        all["data"]["links"].as_array().unwrap(),
        &[&body, &next, &last]
            .into_iter()
            .flat_map(|page| page["data"]["links"].as_array().unwrap().iter().cloned())
            .collect::<Vec<_>>()
    );
    assert!(all["data"]["links"].as_array().unwrap().contains(&json!({
        "parent_room_id":root,"child_room_id":branch,
        "source":"child","order":"A","origin_ts":1,"canonical":false,
    })));
    let claim = |parent| {
        json!({
            "parent_room_id":parent,"child_room_id":leaf,
            "source":"parent_claim","order":null,"origin_ts":1,"canonical":true,
        })
    };
    assert!(all["data"]["links"]
        .as_array()
        .unwrap()
        .contains(&claim(root)));

    for parent in [root, branch] {
        f.state(
            parent,
            "m.room.power_levels",
            "",
            json!({"state_default": 50}),
        )
        .await;
    }
    let (_, demoted) = get(&f.app, &path).await;
    let links = demoted["data"]["links"].as_array().unwrap();
    assert!(
        !links.contains(&claim(root)),
        "an unreciprocated claim loses authority"
    );
    assert!(
        links.contains(&claim(branch)),
        "the reciprocal link still verifies the claim"
    );

    f.state(branch, "m.space.child", leaf, json!({})).await;
    f.state(peer, "m.room.member", &user, json!({"membership":"leave"}))
        .await;
    let (_, remaining) = get(&f.app, &path).await;
    let links = remaining["data"]["links"].as_array().unwrap();
    assert_eq!(links.len(), 2, "only the two cycle edges remain");
    assert!(links.iter().all(|link| link["source"] == "child"));
    assert!(f.acquirer.take().is_empty(), "graph reads are local");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn joined_space_graph_pages_multiple_bridge_sized_branches() {
    let f = joined_room().await;
    f.state(
        &f.room_id,
        "m.room.create",
        "",
        json!({"room_version":"11","type":"m.space"}),
    )
    .await;
    f.sql(
        "INSERT INTO room_summaries
         (account_id, room_id, last_activity_ts, last_event_id, last_event_row_id, last_activity_is_content)
         SELECT $1, '!bridge-' || n || ':localhost', 1, '$fixture', 1, false
         FROM generate_series(1, 4864) n WHERE $2::text <> ''",
    )
    .await;
    f.sql(
        "INSERT INTO room_summaries
         (account_id, room_id, last_activity_ts, last_event_id, last_event_row_id, last_activity_is_content)
         SELECT $1, room_id, 1, '$fixture', 1, false
         FROM (VALUES ('!bridge-space-a:localhost'), ('!bridge-space-b:localhost')) spaces(room_id)
         WHERE room_id <> $2",
    )
    .await;
    let user: String =
        sqlx_core::query_scalar::query_scalar("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    for space in ["!bridge-space-a:localhost", "!bridge-space-b:localhost"] {
        f.state(
            space,
            "m.room.create",
            "",
            json!({"room_version":"11","type":"m.space"}),
        )
        .await;
        f.state(space, "m.room.member", &user, json!({"membership":"join"}))
            .await;
    }
    f.sql(
        "WITH rooms AS (
           SELECT '!bridge-' || n || ':localhost' AS room_id FROM generate_series(1, 4864) n
         ), owner AS (SELECT user_id FROM accounts WHERE account_id = $1)
         INSERT INTO room_state (account_id, room_id, event_type, state_key, event_id, sender, origin_ts, content)
         SELECT $1, room_id, 'm.room.member', user_id, '$member', user_id, 1, '{\"membership\":\"join\"}'::jsonb
         FROM rooms CROSS JOIN owner
         UNION ALL
         SELECT $1, spaces.parent, 'm.space.child', room_id, '$child', user_id, 1, '{\"via\":[\"localhost\"]}'::jsonb
         FROM rooms CROSS JOIN owner
         CROSS JOIN (VALUES ($2::text), ('!bridge-space-a:localhost'), ('!bridge-space-b:localhost')) spaces(parent)",
    )
    .await;
    let path = format!("/v1/accounts/{}/spaces/graph?limit=1000", f.account_id);
    let mut cursor = None;
    let mut children = std::collections::HashSet::new();
    for expected in std::iter::repeat_n(1000, 14).chain([592]) {
        let page = cursor.map_or_else(|| path.clone(), |cursor| format!("{path}&cursor={cursor}"));
        let (status, body) = get(&f.app, &page).await;
        assert_eq!(status, StatusCode::OK);
        let links = body["data"]["links"].as_array().unwrap();
        assert_eq!(links.len(), expected);
        for link in links {
            let parent = link["parent_room_id"].as_str().unwrap();
            assert!([
                f.room_id.as_str(),
                "!bridge-space-a:localhost",
                "!bridge-space-b:localhost"
            ]
            .contains(&parent));
            assert!(children.insert((
                parent.to_owned(),
                link["child_room_id"].as_str().unwrap().to_owned()
            )));
        }
        cursor = body["data"]["next_cursor"].as_str().map(str::to_owned);
    }
    assert!(cursor.is_none());
    assert_eq!(children.len(), 3 * 4864);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn nested_space_browse_only_queues_for_an_explicit_joined_root_request() {
    let f = joined_room().await;
    let base = format!("/v1/accounts/{}", f.account_id);
    let browse = format!("{base}/rooms/{}/space/browse", f.room_id);
    let sidebar = format!("{base}/spaces/discovered");
    let token = bearer();
    let post = async |path: &str| request(&f.app, "POST", path, None, Some(&token)).await;
    assert_eq!(post(&browse).await.0, StatusCode::NOT_FOUND);
    f.state(&f.room_id, "m.room.create", "", json!({"type":"m.space"}))
        .await;
    for path in [&browse, &sidebar] {
        assert_eq!(get(&f.app, path).await.0, StatusCode::OK);
    }
    assert!(f.acquirer.take().is_empty());
    assert_eq!(
        post(&format!("{base}/rooms/!unknown:localhost/space/browse"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    f.store
        .flag_room_upstream_suspect(f.account_id, &f.room_id, "test")
        .await
        .unwrap();
    assert!(f
        .store
        .mark_room_upstream_gone(f.account_id, &f.room_id, "test")
        .await
        .unwrap());
    assert_eq!(post(&browse).await.0, StatusCode::NOT_FOUND);
    assert!(f.acquirer.take().is_empty());
    f.store
        .clear_room_upstream_reconcile(f.account_id, &f.room_id)
        .await
        .unwrap();

    let (status, body) = post(&browse).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["state"], "queued");
    assert_eq!(post(&browse).await.0, StatusCode::OK);
    assert_eq!(
        get(&f.app, &sidebar).await.1["data"]["memberships"],
        json!([])
    );
    assert_eq!(get(&f.app, &browse).await.1["data"]["links"], json!([]));
    assert_eq!(f.acquirer.take(), [RoomDetailJob::BrowseHierarchy]);
    assert_eq!(
        get(&f.app, &format!("{sidebar}?cursor=malformed")).await.0,
        StatusCode::BAD_REQUEST
    );
    let child = "!opaque-child";
    f.state(
        &f.room_id,
        "m.space.child",
        child,
        json!({"via": ["bad host", "Relay.test", "relay.test", "backup.test", "third.test"]}),
    )
    .await;
    sqlx_core::query::query(
        "INSERT INTO space_browse_crawl
         (account_id, space_id, generation, outcome, page_limit, rooms_cached, started_at)
         VALUES ($1, $2, 1, 'in_progress', 50, 1, (extract(epoch FROM now()) * 1000)::bigint)",
    )
    .bind(f.account_id)
    .bind(&f.room_id)
    .execute(f.store.pool())
    .await
    .unwrap();
    sqlx_core::query::query(
        "INSERT INTO space_browse_rooms
         (account_id, space_id, room_id, summary, withheld, children, observed_at)
         SELECT account_id, space_id, $3, '{}'::jsonb, '[]'::jsonb, '{}'::jsonb, started_at
         FROM space_browse_crawl WHERE account_id = $1 AND space_id = $2",
    )
    .bind(f.account_id)
    .bind(&f.room_id)
    .bind(child)
    .execute(f.store.pool())
    .await
    .unwrap();
    let (status, body) = get(&f.app, &browse).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["links"][0]["child_room_id"], child);
    assert_eq!(
        body["data"]["links"][0]["via"],
        json!(["Relay.test", "backup.test", "third.test"])
    );
    assert!(f.acquirer.take().is_empty());
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_page_uses_cached_roles_and_only_pages_schedule_acquisition() {
    use common::{PowerLevelsCall, StubPowerLevels};
    let f = joined_room().await;
    let levels = Arc::new(StubPowerLevels::with_read(axon_core::ResolvedPowerLevels {
        users_default: 7,
        users: [("@b:localhost".to_owned(), 50)].into(),
        privileged_creators: vec!["@a:localhost".into()],
        ..Default::default()
    }));
    let app = axon_api::router(
        read_state(f.store.clone())
            .with_power_levels(levels.clone())
            .with_room_detail_acquisition(f.acquirer.clone()),
    );
    for (id, name, membership) in [
        ("@a:localhost", "José", "join"),
        ("@b:localhost", "Jose", "join"),
        ("@c:localhost", "Jose", "invite"),
        ("@d:localhost", "Jose", "ban"),
        ("@e:localhost", "Jose", "knock"),
        ("@f:localhost", "Jose", "leave"),
    ] {
        f.state(
            &f.room_id,
            "m.room.member",
            id,
            json!({"membership":membership,"displayname":name}),
        )
        .await;
    }
    let url = format!("/v1/accounts/{}/rooms/{}/members", f.account_id, f.room_id);
    let page = format!("{url}/page?q=JOSE&limit=2");
    let (status, body) = get(&app, &page).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["total"], 5);
    assert_eq!(data["complete"], false);
    assert_eq!(
        data["snapshot"],
        json!({"status":"unknown","fetched_at":null,"expires_at":null,
        "refresh":{"state":"queued","failure":null,"next_attempt_at":null}})
    );
    assert_eq!(data["roles"], "resolved");
    assert_eq!(
        data["members"][0],
        json!({"user_id":"@a:localhost","membership":"join","display_name":"José",
        "avatar_url":null,"power_level":"infinite","is_creator":true})
    );
    assert_eq!(data["members"][1]["power_level"], 50);
    assert_eq!(data["members"][1]["is_creator"], false);
    assert_eq!(
        levels.calls(),
        [PowerLevelsCall::CachedRead {
            account_id: f.account_id,
            room_id: f.room_id.clone()
        }]
    );

    // Removing the boundary member cannot skip the next invitation.
    let cursor = data["next_cursor"].as_str().unwrap();
    f.state(
        &f.room_id,
        "m.room.member",
        "@b:localhost",
        json!({"membership":"leave"}),
    )
    .await;
    let (_, body) = get(
        &app,
        &format!("{page}&cursor={cursor}&membership=join,invite,knock,ban"),
    )
    .await;
    let data = &body["data"];
    assert_eq!(data["total"], 4);
    assert_eq!(data["members"][0]["user_id"], "@c:localhost");
    assert_eq!(data["members"][0]["power_level"], 7);
    assert_eq!(data["members"][1]["membership"], "knock");
    let last = data["next_cursor"].as_str().unwrap();
    let (_, body) = get(&app, &format!("{page}&cursor={last}")).await;
    assert_eq!(body["data"]["members"][0]["membership"], "ban");
    assert_eq!(body["data"]["next_cursor"], Value::Null);
    let (_, body) = get(
        &app,
        &format!("{url}/page?membership=invite,join&min_level=999"),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["members"][0]["is_creator"], true);
    let (_, body) = get(&app, &format!("{url}/page?q=%40C%3Aloc")).await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(f.acquirer.take(), vec![RoomDetailJob::Members; 5]);
    let (_, body) = get(&app, &url).await;
    assert!(body["data"].is_array());
    assert!(f.acquirer.take().is_empty());
    let n = levels.calls().len();
    for query in [
        "membership=leave",
        "membership=join,broken",
        "membership=",
        "limit=0",
        "limit=501",
        "cursor=???",
        &format!("cursor={cursor}"),
    ] {
        assert_eq!(
            get(&app, &format!("{url}/page?{query}")).await.0,
            StatusCode::BAD_REQUEST,
            "{query}"
        );
    }
    // With no current join the projection is still readable, but even a
    // populated SDK cache cannot supply current roles.
    let (status, body) = get(
        &app,
        &format!(
            "/v1/accounts/{}/rooms/!unknown:localhost/members/page",
            f.account_id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["roles"], "unavailable");
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(levels.calls().len(), n);
    assert!(f.acquirer.take().is_empty());
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_page_withholds_redacted_profiles_and_unavailable_roles() {
    let f = joined_room().await;
    let state = RoomStateUpsert {
        account_id: f.account_id,
        room_id: &f.room_id,
        event_type: "m.room.member",
        state_key: "@private:localhost",
        event_id: "$redacted",
        sender: "@private:localhost",
        origin_ts: 4,
        content: Some(
            json!({"membership":"join","displayname":"Sensitive","avatar_url":"mxc://localhost/private"}),
        ),
    };
    f.store
        .upsert_room_state_with_redaction(
            &state,
            None,
            RoomStateRedaction::Redacted { event_id: None },
        )
        .await
        .unwrap();
    let url = format!(
        "/v1/accounts/{}/rooms/{}/members/page",
        f.account_id, f.room_id
    );
    let (status, body) = get(&f.app, &format!("{url}?q=private")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["roles"], "unavailable");
    assert_eq!(
        body["data"]["members"],
        json!([{"user_id":"@private:localhost","membership":"join",
        "display_name":null,"avatar_url":null,"power_level":null,"is_creator":null}])
    );
    assert_eq!(
        get(&f.app, &format!("{url}?q=sensitive")).await.1["data"]["total"],
        0
    );
    let (status, body) = get(&f.app, &format!("{url}?min_level=0")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "roles_unavailable");
    assert_eq!(f.acquirer.take(), vec![RoomDetailJob::Members; 3]);
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn redacted_join_allows_cached_member_roles_but_never_acquisition() {
    let f = joined_room().await;
    let user = f
        .store
        .get_account(f.account_id)
        .await
        .unwrap()
        .unwrap()
        .user_id;
    let levels = Arc::new(common::StubPowerLevels::with_read(
        axon_core::ResolvedPowerLevels {
            privileged_creators: vec![user.clone()],
            ..Default::default()
        },
    ));
    let app = axon_api::router(
        read_state(f.store.clone())
            .with_power_levels(levels.clone())
            .with_room_detail_acquisition(f.acquirer.clone()),
    );
    f.store
        .upsert_room_state_with_redaction(
            &RoomStateUpsert {
                account_id: f.account_id,
                room_id: &f.room_id,
                event_type: "m.room.member",
                state_key: &user,
                event_id: "$redacted-join",
                sender: &user,
                origin_ts: 2,
                content: Some(json!({"membership":"join"})),
            },
            Some(&user),
            RoomStateRedaction::Redacted { event_id: None },
        )
        .await
        .unwrap();
    assert_eq!(
        f.store
            .joined_epoch(f.account_id, &f.room_id)
            .await
            .unwrap(),
        None
    );
    let path = format!(
        "/v1/accounts/{}/rooms/{}/members/page?min_level=50",
        f.account_id, f.room_id
    );
    let (status, body) = get(&app, &path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["roles"], "resolved");
    assert_eq!(body["data"]["members"][0]["power_level"], "infinite");
    assert_eq!(body["data"]["members"][0]["user_id"], user);
    assert_eq!(levels.calls().len(), 1);
    assert!(f.acquirer.take().is_empty());
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn repairing_a_redacted_join_keeps_the_snapshot_without_refreshing_it() {
    let f = joined_room().await;
    let user = f
        .store
        .get_account(f.account_id)
        .await
        .unwrap()
        .unwrap()
        .user_id;
    let join = f
        .store
        .room_state(f.account_id, &f.room_id, "m.room.member", &user)
        .await
        .unwrap()
        .unwrap();
    let epoch = f
        .store
        .joined_epoch(f.account_id, &f.room_id)
        .await
        .unwrap()
        .unwrap();
    let rows = [
        (&user[..], join.event_id.as_str()),
        ("@peer:localhost", "$peer"),
    ]
    .into_iter()
    .map(|(id, event)| axon_store::SnapshotMember {
        state_key: id.into(),
        event_id: event.into(),
        origin_ts: 1,
        membership: "join".into(),
        sender: Some(id.into()),
        redacted: false,
        display_name: Some("Profile".into()),
        avatar_url: None,
    })
    .collect();
    f.store
        .record_room_detail(
            f.account_id,
            &f.room_id,
            epoch,
            DetailKind::Members,
            "",
            &DetailOutcome::Members {
                rows,
                ttl_ms: 3_600_000,
            },
        )
        .await
        .unwrap();
    f.sql(
        "UPDATE room_detail_acquisitions SET expires_at = 0 WHERE account_id = $1 AND room_id = $2",
    )
    .await;
    assert!(f
        .store
        .reconcile_redacted_room_state(
            &RoomStateUpsert {
                account_id: f.account_id,
                room_id: &f.room_id,
                event_type: "m.room.member",
                state_key: &user,
                event_id: &join.event_id,
                sender: &user,
                origin_ts: 1,
                content: Some(json!({"membership":"join"})),
            },
            None
        )
        .await
        .unwrap());
    let path = format!(
        "/v1/accounts/{}/rooms/{}/members/page",
        f.account_id, f.room_id
    );
    let (status, body) = get(&f.app, &path).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["snapshot"]["status"], "available");
    assert_eq!(data["complete"], true);
    assert_eq!(data["total"], 2);
    let members = data["members"].as_array().unwrap();
    assert!(members
        .iter()
        .any(|m| m["user_id"] == user && m["display_name"].is_null()));
    assert!(members
        .iter()
        .any(|m| m["user_id"] == "@peer:localhost" && m["display_name"] == "Profile"));
    assert!(f.acquirer.take().is_empty());
    f.store.delete_account_row(f.account_id).await.unwrap();
}

/// Run with --release --ignored --nocapture against a disposable database.
/// Walk to the deep cursor through the public API, including role resolution,
/// response serialization and parsing in each timed request.
#[tokio::test]
#[ignore = "ADR 0137 page cost at the cap, requires Postgres"]
async fn member_pages_at_snapshot_cap() {
    let f = joined_room().await;
    let app = axon_api::router(read_state(f.store.clone()).with_power_levels(Arc::new(
        common::StubPowerLevels::with_read(Default::default()),
    )));
    let epoch = f
        .store
        .joined_epoch(f.account_id, &f.room_id)
        .await
        .unwrap()
        .unwrap();
    let own: String =
        sqlx_core::query_scalar::query_scalar("SELECT user_id FROM accounts WHERE account_id = $1")
            .bind(f.account_id)
            .fetch_one(f.store.pool())
            .await
            .unwrap();
    let rows = (0..20_000)
        .map(|i| {
            let user = if i == 0 {
                own.clone()
            } else {
                format!("@member{i:05}:localhost")
            };
            axon_store::SnapshotMember {
                state_key: user.clone(),
                sender: Some(user),
                event_id: format!("$event{i}"),
                origin_ts: 20,
                membership: "join".into(),
                redacted: false,
                display_name: Some(format!("José {:05}", (i * 7919) % 20_000)),
                avatar_url: Some(format!("mxc://localhost/avatar{i}")),
            }
        })
        .collect();
    let outcome = DetailOutcome::Members {
        rows,
        ttl_ms: 3_600_000,
    };
    for expected in [
        axon_store::DetailWrite::Changed,
        axon_store::DetailWrite::Unchanged,
    ] {
        let started = std::time::Instant::now();
        assert_eq!(
            f.store
                .record_room_detail(
                    f.account_id,
                    &f.room_id,
                    epoch,
                    DetailKind::Members,
                    "",
                    &outcome
                )
                .await
                .unwrap(),
            expected
        );
        eprintln!("{expected:?} at cap in {:?}", started.elapsed());
    }
    let path = format!(
        "/v1/accounts/{}/rooms/{}/members/page?limit=100",
        f.account_id, f.room_id
    );
    let mut deep = path.clone();
    for _ in 0..39 {
        let (_, body) = get(&app, &deep.replace("limit=100", "limit=500")).await;
        let cursor = body["data"]["next_cursor"].as_str().unwrap();
        deep = format!("{path}&cursor={cursor}");
    }
    for url in [&path, &deep] {
        let mut times = vec![];
        for _ in 0..10 {
            let now = std::time::Instant::now();
            let (status, body) = get(&app, url).await;
            times.push(now.elapsed());
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["data"]["total"], 20_000);
            assert_eq!(body["data"]["complete"], true);
            assert_eq!(body["data"]["members"].as_array().unwrap().len(), 100);
        }
        times.sort();
        eprintln!("100 rows, deep={}: {times:?}", url == &deep);
    }
    f.store.delete_account_row(f.account_id).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn member_pages_merge_before_filtering_and_report_refresh_coverage() {
    let f = joined_room().await;
    let path = format!("/v1/accounts/{}/rooms/{}/members", f.account_id, f.room_id);
    let page = format!("{path}/page?q=Jose&membership=join");
    let epoch = f
        .store
        .joined_epoch(f.account_id, &f.room_id)
        .await
        .unwrap()
        .unwrap();
    let record = |outcome| {
        let store = f.store.clone();
        let room = f.room_id.clone();
        async move {
            store
                .record_room_detail(
                    f.account_id,
                    &room,
                    epoch,
                    DetailKind::Members,
                    "",
                    &outcome,
                )
                .await
                .unwrap()
        }
    };
    let rows = ["join", "leave"]
        .into_iter()
        .map(|membership| axon_store::SnapshotMember {
            state_key: format!("@{membership}:localhost"),
            event_id: format!("${membership}"),
            origin_ts: 1,
            membership: membership.into(),
            sender: (membership == "join").then(|| "@join:localhost".into()),
            redacted: false,
            display_name: (membership == "join").then(|| "José".into()),
            avatar_url: None,
        })
        .collect();
    let answer = DetailOutcome::Members {
        rows,
        ttl_ms: 3_600_000,
    };
    for status in ["forbidden", "too_large"] {
        record(answer.clone()).await;
        // Even an equal-time projection written last loses to the departure.
        f.state(
            &f.room_id,
            "m.room.member",
            "@leave:localhost",
            json!({"membership":"join","displayname":"Jose"}),
        )
        .await;
        let body = get(&f.app, &page).await.1;
        let data = &body["data"];
        assert_eq!(data["total"], 1);
        assert_eq!(data["members"][0]["user_id"], "@join:localhost");
        assert_eq!(data["snapshot"]["status"], "available");
        assert_eq!(data["complete"], true);
        let legacy = get(&f.app, &path).await.1;
        assert!(legacy["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["user_id"] != "@join:localhost"));
        assert!(f.acquirer.take().is_empty());

        f.sql("UPDATE room_detail_acquisitions SET expires_at = 0 WHERE account_id = $1 AND room_id = $2").await;
        let body = get(&f.app, &page).await.1;
        assert_eq!(body["data"]["snapshot"]["refresh"]["state"], "queued");
        assert_eq!(body["data"]["complete"], true);
        assert_eq!(f.acquirer.take(), [RoomDetailJob::Members]);

        record(DetailOutcome::Failure {
            category: "unauthorized",
            retry_after_ms: None,
            min_backoff_ms: 60_000,
            max_backoff_ms: 1_800_000,
        })
        .await;
        let body = get(&f.app, &page).await.1;
        assert_eq!(body["data"]["complete"], false);
        assert_eq!(body["data"]["members"][0]["user_id"], "@join:localhost");
        assert_eq!(
            body["data"]["snapshot"]["refresh"]["failure"],
            "unauthorized"
        );
        assert!(f.acquirer.take().is_empty());

        record(DetailOutcome::Answer {
            status,
            value: None,
            ttl_ms: 3_600_000,
        })
        .await;
        let body = get(&f.app, &page).await.1;
        assert_eq!(body["data"]["complete"], false);
        assert_eq!(body["data"]["snapshot"]["status"], status);
        assert_eq!(body["data"]["members"][0]["user_id"], "@leave:localhost");
        assert!(f.acquirer.take().is_empty());
        let count: i64 = sqlx_core::query_scalar::query_scalar(
            "SELECT count(*) FROM room_member_snapshots WHERE account_id = $1",
        )
        .bind(f.account_id)
        .fetch_one(f.store.pool())
        .await
        .unwrap();
        assert_eq!(count, 0);
    }
    f.store.delete_account_row(f.account_id).await.unwrap();
}
