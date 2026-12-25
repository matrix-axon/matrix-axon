//! Handler tests for the notification-settings routes (ADR 0145 § 1): a
//! room's mode, and the account defaults and keywords.
//!
//! Drives the real router with a [`StubNotificationSettings`] in place of the
//! SDK gateway, asserting routing, request decoding (including the refusals
//! of a default of `mute` and of unknown fields), the response shapes, and
//! `SendError` → HTTP-status mapping, without a homeserver.
//!
//! ```sh
//! createdb -h /var/run/postgresql axon_test_notif
//! DATABASE_URL="postgres:///axon_test_notif?host=/var/run/postgresql" \
//!   cargo test -p axon-api --test notification_settings -- --ignored
//! ```

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axon_api::{AppState, NotificationSettingsSender, SendError};
use axon_core::{
    AccountNotificationSettings, AccountNotificationSettingsChange, DefaultNotificationMode,
    KeywordChange, NewKeyword, NotificationDefaults, NotificationDefaultsChange,
    RoomNotificationMode, RoomNotificationSetting, RoomNotificationState,
};
use axon_store::Store;
use axum::http::StatusCode;
use common::{
    send_json, StubDeviceList, StubLifecycle, StubMediaProxy, StubSender, StubTokenVerifier,
    StubTrust, StubVerification,
};
use serde_json::{json, Value};
use uuid::Uuid;

/// One call the stub received.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Room(Uuid, String),
    SetRoom(Uuid, String, RoomNotificationSetting),
    Account(Uuid),
    SetAccount(Uuid, AccountNotificationSettingsChange),
}

/// Records calls and answers each with a preset state or error.
struct StubNotificationSettings {
    calls: Mutex<Vec<Call>>,
    room: RoomNotificationState,
    account: AccountNotificationSettings,
    error: Mutex<Option<SendError>>,
}

impl StubNotificationSettings {
    fn ok() -> Self {
        Self {
            calls: Mutex::default(),
            room: RoomNotificationState {
                setting: RoomNotificationSetting::Default,
                effective: RoomNotificationMode::MentionsAndKeywordsOnly,
            },
            account: AccountNotificationSettings {
                all_disabled: false,
                keywords: vec!["axon".to_owned(), "Release notes".to_owned()],
                defaults: NotificationDefaults {
                    group_encrypted: DefaultNotificationMode::AllMessages,
                    group_unencrypted: DefaultNotificationMode::MentionsAndKeywordsOnly,
                    one_to_one_encrypted: DefaultNotificationMode::AllMessages,
                    one_to_one_unencrypted: DefaultNotificationMode::AllMessages,
                },
            },
            error: Mutex::default(),
        }
    }

    fn failing(error: SendError) -> Self {
        let stub = Self::ok();
        *stub.error.lock().unwrap() = Some(error);
        stub
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn answer<T>(&self, call: Call, value: T) -> Result<T, SendError> {
        self.calls.lock().unwrap().push(call);
        match self.error.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(value),
        }
    }
}

#[async_trait]
impl NotificationSettingsSender for StubNotificationSettings {
    async fn room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<RoomNotificationState, SendError> {
        self.answer(Call::Room(account_id, room_id.to_owned()), self.room)
    }

    async fn set_room_notification_mode(
        &self,
        account_id: Uuid,
        room_id: &str,
        setting: RoomNotificationSetting,
    ) -> Result<RoomNotificationState, SendError> {
        let effective = match setting {
            RoomNotificationSetting::Mode(mode) => mode,
            RoomNotificationSetting::Default => self.room.effective,
        };
        self.answer(
            Call::SetRoom(account_id, room_id.to_owned(), setting),
            RoomNotificationState { setting, effective },
        )
    }

    async fn notification_settings(
        &self,
        account_id: Uuid,
    ) -> Result<AccountNotificationSettings, SendError> {
        self.answer(Call::Account(account_id), self.account.clone())
    }

    async fn set_notification_settings(
        &self,
        account_id: Uuid,
        change: AccountNotificationSettingsChange,
    ) -> Result<AccountNotificationSettings, SendError> {
        self.answer(Call::SetAccount(account_id, change), self.account.clone())
    }
}

async fn app(settings: Arc<StubNotificationSettings>) -> axum::Router {
    let url =
        std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
    let store = Store::connect(&url, 5).await.expect("connect + migrate");
    let (live, _rx) = tokio::sync::broadcast::channel(16);
    axon_api::router(
        AppState::new(
            store,
            live,
            Arc::new(StubSender::ok("$unused:localhost")),
            Arc::new(StubLifecycle::ok(Uuid::nil())),
            Arc::new(StubVerification::ok("$unused-flow")),
            Arc::new(StubTrust::ok()),
            Arc::new(StubDeviceList::ok()),
            Arc::new(StubTokenVerifier::ok()),
            Arc::new(StubMediaProxy),
            None,
        )
        .with_notification_settings(settings),
    )
}

const ROOM: &str = "!room:localhost";

fn room_uri(account_id: Uuid) -> String {
    format!("/v1/accounts/{account_id}/rooms/{ROOM}/notification-mode")
}

fn account_uri(account_id: Uuid) -> String {
    format!("/v1/accounts/{account_id}/notification-settings")
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_room_mode_names_the_setting_and_the_effective_mode() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();

    let (status, body) = send_json(&app, "GET", &room_uri(account_id), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({ "mode": "default", "effective_mode": "mentions_and_keywords" })
    );
    assert_eq!(stub.calls(), vec![Call::Room(account_id, ROOM.to_owned())]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_room_mode_decodes_every_wire_name() {
    let account_id = Uuid::new_v4();
    for (wire, setting) in [
        (
            "all",
            RoomNotificationSetting::Mode(RoomNotificationMode::AllMessages),
        ),
        (
            "mentions_and_keywords",
            RoomNotificationSetting::Mode(RoomNotificationMode::MentionsAndKeywordsOnly),
        ),
        (
            "mute",
            RoomNotificationSetting::Mode(RoomNotificationMode::Mute),
        ),
        ("default", RoomNotificationSetting::Default),
    ] {
        let stub = Arc::new(StubNotificationSettings::ok());
        let app = app(stub.clone()).await;
        let (status, body) = send_json(
            &app,
            "PUT",
            &room_uri(account_id),
            Some(json!({ "mode": wire })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{wire}: {body}");
        assert_eq!(body["data"]["mode"], wire, "the write's result is echoed");
        assert_eq!(
            stub.calls(),
            vec![Call::SetRoom(account_id, ROOM.to_owned(), setting)],
            "{wire}"
        );
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_room_mode_refuses_unknown_modes_and_fields_before_the_port() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();
    for body in [
        json!({ "mode": "loud" }),
        json!({}),
        json!({ "mode": "mute", "threads": "none" }),
    ] {
        let (status, response) =
            send_json(&app, "PUT", &room_uri(account_id), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
    }
    assert!(stub.calls().is_empty());
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn port_errors_map_to_their_statuses() {
    let account_id = Uuid::new_v4();
    for (error, expected) in [
        (SendError::NotFound("room".into()), StatusCode::NOT_FOUND),
        (SendError::PushRulesChanged, StatusCode::CONFLICT),
        (
            SendError::Invalid("not joined".into()),
            StatusCode::BAD_REQUEST,
        ),
        (
            SendError::Upstream("push rules".into()),
            StatusCode::BAD_GATEWAY,
        ),
        (
            SendError::Unavailable("offline".into()),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            SendError::Timeout("slow".into()),
            StatusCode::GATEWAY_TIMEOUT,
        ),
    ] {
        let app = app(Arc::new(StubNotificationSettings::failing(error))).await;
        let (status, body) = send_json(
            &app,
            "PUT",
            &room_uri(account_id),
            Some(json!({ "mode": "mute" })),
        )
        .await;
        assert_eq!(status, expected, "{body}");
        assert!(
            body["error"].is_object() || body["error"].is_string(),
            "{body}"
        );
        if expected == StatusCode::CONFLICT {
            assert!(body.to_string().contains("push_rules_changed"), "{body}");
        }
    }
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn get_account_settings_nests_defaults_by_kind() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();

    let (status, body) = send_json(&app, "GET", &account_uri(account_id), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({
            "defaults": {
                "group": { "encrypted": "all", "unencrypted": "mentions_and_keywords" },
                "one_to_one": { "encrypted": "all", "unencrypted": "all" },
            },
            "all_disabled": false,
            "keywords": ["axon", "Release notes"],
        })
    );
    assert_eq!(stub.calls(), vec![Call::Account(account_id)]);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_account_settings_passes_all_disabled_on_its_own() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();

    let (status, body) = send_json(
        &app,
        "PUT",
        &account_uri(account_id),
        Some(json!({ "all_disabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stub.calls(),
        vec![Call::SetAccount(
            account_id,
            AccountNotificationSettingsChange {
                all_disabled: Some(true),
                ..Default::default()
            }
        )]
    );
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_account_settings_passes_only_the_named_defaults() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();

    let (status, body) = send_json(
        &app,
        "PUT",
        &account_uri(account_id),
        Some(json!({
            "defaults": {
                "group": { "unencrypted": "all" },
                "one_to_one": { "encrypted": "mentions_and_keywords" },
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["defaults"].is_object(), "{body}");
    assert_eq!(
        stub.calls(),
        vec![Call::SetAccount(
            account_id,
            AccountNotificationSettingsChange {
                all_disabled: None,
                keyword: None,
                defaults: NotificationDefaultsChange {
                    group_unencrypted: Some(DefaultNotificationMode::AllMessages),
                    one_to_one_encrypted: Some(DefaultNotificationMode::MentionsAndKeywordsOnly),
                    ..Default::default()
                },
            }
        )]
    );

    // An empty change is a read through the write path, not an error.
    let (status, _) = send_json(&app, "PUT", &account_uri(account_id), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        stub.calls().last(),
        Some(&Call::SetAccount(
            account_id,
            AccountNotificationSettingsChange::default()
        ))
    );
}

/// An added keyword is trimmed. A removed one is passed as it is, because it
/// may be one another client made.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_account_settings_adds_or_removes_one_keyword() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();
    let cases = [
        (
            json!({ "add_keyword": "  Axon*  " }),
            KeywordChange::Add(NewKeyword::parse("Axon*").unwrap()),
        ),
        (
            json!({ "remove_keyword": " .and/or " }),
            KeywordChange::Remove(" .and/or ".to_owned()),
        ),
    ];
    for (body, keyword) in cases {
        let (status, response) =
            send_json(&app, "PUT", &account_uri(account_id), Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{body}: {response}");
        assert_eq!(
            response["data"]["keywords"],
            json!(["axon", "Release notes"])
        );
        let expected = AccountNotificationSettingsChange {
            keyword: Some(keyword),
            ..Default::default()
        };
        // Compared outside `assert_eq!`, whose message leaves the keyword out.
        assert!(
            stub.calls().last() == Some(&Call::SetAccount(account_id, expected)),
            "{body}"
        );
    }
}

/// Refused before the port is asked, with a message that says why and does
/// not repeat the keyword, since errors are logged.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_account_settings_refuses_a_keyword_that_cannot_be_added() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();
    let cases = [
        (json!({ "add_keyword": "  " }), "cannot be empty"),
        (json!({ "add_keyword": ".private" }), "start with a period"),
        (json!({ "add_keyword": "private/word" }), "contain a slash"),
        (json!({ "add_keyword": "*" }), "wildcards"),
        (
            json!({ "add_keyword": "private".repeat(20) }),
            "at most 100 characters",
        ),
        (
            json!({ "add_keyword": "private", "remove_keyword": "private" }),
            "cannot be used together",
        ),
    ];
    for (body, reason) in cases {
        let (status, response) =
            send_json(&app, "PUT", &account_uri(account_id), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
        let response = response.to_string();
        assert!(response.contains(reason), "{body}: {response}");
        assert!(!response.contains("private"), "{body}: {response}");
    }
    assert!(stub.calls().is_empty());
}

/// Matrix cannot store a default of mute, and `default` has no meaning for
/// the default itself, so both are refused before anything is written. So is
/// a field this server does not know, rather than silently dropped.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn put_account_settings_refuses_mute_default_and_unknown_fields() {
    let stub = Arc::new(StubNotificationSettings::ok());
    let app = app(stub.clone()).await;
    let account_id = Uuid::new_v4();
    let bodies: [Value; 5] = [
        json!({ "defaults": { "group": { "encrypted": "mute" } } }),
        json!({ "defaults": { "one_to_one": { "unencrypted": "default" } } }),
        json!({ "threads_default": "none" }),
        json!({ "defaults": { "dm": { "encrypted": "all" } } }),
        json!({ "defaults": { "group": { "encrypted": "all", "invites": "all" } } }),
    ];
    for body in bodies {
        let (status, response) =
            send_json(&app, "PUT", &account_uri(account_id), Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
    }
    assert!(stub.calls().is_empty());
}
