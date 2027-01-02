//! Inspection against a loopback homeserver and a real SDK client, whose
//! crypto store the tests also hold.

use std::future::Future;
use std::sync::Mutex;

use axon_core::backup_coverage::BackupCoverageOutcome;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use matrix_sdk::{
    authentication::matrix::MatrixSession,
    cross_process_lock::CrossProcessLockConfig,
    ruma::{
        api::MatrixVersion,
        serde::{base64::Standard, Base64},
    },
    SessionMeta, SessionTokens,
};
use matrix_sdk_base::{
    crypto::{
        olm::SenderData,
        store::{types::Changes, MemoryStore},
        types::EventEncryptionAlgorithm,
        vodozemac::{
            megolm::GroupSession, pk_encryption::PkEncryption, Curve25519PublicKey,
            Curve25519SecretKey, Ed25519SecretKey,
        },
    },
    store::StoreConfig,
};
use serde_json::json;

use super::*;
use crate::homeserver_gate::HomeserverGate;

const ROOM: &str = "!coverage:localhost";

fn room() -> OwnedRoomId {
    RoomId::parse(ROOM).unwrap()
}

/// One backup version as the loopback homeserver stores it.
#[derive(Clone)]
pub(crate) struct StoredVersion {
    pub(crate) etag: u64,
    algorithm: Value,
    sessions: BTreeMap<String, Value>,
    /// Counted by the homeserver, but not returned.
    withheld: u64,
}

impl StoredVersion {
    pub(crate) fn new(key: &BackupDecryptionKey) -> Self {
        Self {
            etag: 1,
            algorithm: json!({
                "algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
                "auth_data": {
                    "public_key": key.megolm_v1_public_key().to_base64(),
                    "signatures": {}
                }
            }),
            sessions: BTreeMap::new(),
            withheld: 0,
        }
    }

    pub(crate) async fn with(
        mut self,
        key: &BackupDecryptionKey,
        session: &InboundGroupSession,
    ) -> Self {
        let entry = key
            .megolm_v1_public_key()
            .encrypt(session.clone())
            .await
            .unwrap();
        self.sessions
            .insert(session.session_id().to_owned(), json!(entry));
        self
    }

    /// `session` as gomuks uploaded it until May 2025: the list of devices
    /// that forwarded it is `null` instead of empty.
    async fn with_null_chain(
        self,
        key: &BackupDecryptionKey,
        session: &InboundGroupSession,
    ) -> Self {
        let mut room_key = json!(session.to_backup().await);
        room_key["forwarding_curve25519_key_chain"] = Value::Null;
        self.with_plaintext(key, session, &room_key)
    }

    /// An entry for `session` that decrypts to `plaintext`.
    fn with_plaintext(
        mut self,
        key: &BackupDecryptionKey,
        session: &InboundGroupSession,
        plaintext: &Value,
    ) -> Self {
        let public_key =
            Curve25519PublicKey::from_base64(&key.megolm_v1_public_key().to_base64()).unwrap();
        let message = PkEncryption::from_key(public_key)
            .encrypt(plaintext.to_string().as_bytes())
            .unwrap();
        let encode = |bytes| Base64::<Standard>::new(bytes).encode();
        let entry = json!({
            "first_message_index": 0,
            "forwarded_count": 0,
            "is_verified": false,
            "session_data": {
                "ciphertext": encode(message.ciphertext),
                "mac": encode(message.mac),
                "ephemeral": message.ephemeral_key.to_base64(),
            }
        });
        self.sessions.insert(session.session_id().to_owned(), entry);
        self
    }

    fn info(&self, version: u64) -> Response {
        let mut info = self.algorithm.clone();
        info["version"] = json!(version.to_string());
        info["etag"] = json!(self.etag.to_string());
        info["count"] = json!(self.sessions.len() as u64 + self.withheld);
        Json(info).into_response()
    }
}

type Change = Box<dyn FnOnce(&mut BTreeMap<u64, StoredVersion>) + Send>;

#[derive(Default)]
pub(crate) struct Backups {
    pub(crate) versions: BTreeMap<u64, StoredVersion>,
    /// Bump the version's etag on this many further key downloads.
    churn: usize,
    /// Answer metadata reads of these versions with a 500.
    pub(crate) broken: Vec<u64>,
    /// Runs once, when a version is next read by its number.
    on_probe: Option<Change>,
    pub(crate) downloads: usize,
    /// Never answer a download of a version's keys.
    pub(crate) stalled: bool,
}

pub(crate) type Shared = Arc<Mutex<Backups>>;

fn unavailable() -> Response {
    let body = json!({"errcode": "M_UNKNOWN", "error": "fixture"});
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn not_found() -> Response {
    let body = json!({"errcode": "M_NOT_FOUND", "error": "fixture"});
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}

pub(crate) fn app(backups: Shared) -> Router {
    let latest = |State(backups): State<Shared>| async move {
        let backups = backups.lock().unwrap();
        match backups.versions.last_key_value() {
            Some((version, _)) if backups.broken.contains(version) => unavailable(),
            Some((version, stored)) => stored.info(*version),
            None => not_found(),
        }
    };
    let by_version = |State(backups): State<Shared>, Path(version): Path<u64>| async move {
        let mut backups = backups.lock().unwrap();
        if let Some(change) = backups.on_probe.take() {
            change(&mut backups.versions);
        }
        if backups.broken.contains(&version) {
            return unavailable();
        }
        match backups.versions.get(&version) {
            Some(stored) => stored.info(version),
            None => not_found(),
        }
    };
    let keys = |State(backups): State<Shared>, Query(query): Query<HashMap<String, u64>>| async move {
        let stalled = {
            let mut backups = backups.lock().unwrap();
            backups.downloads += 1;
            backups.stalled
        };
        if stalled {
            std::future::pending::<()>().await;
        }
        let mut backups = backups.lock().unwrap();
        let churn = backups.churn > 0;
        backups.churn = backups.churn.saturating_sub(1);
        let Some(stored) = backups.versions.get_mut(&query["version"]) else {
            return not_found();
        };
        let body = json!({"rooms": {(ROOM): {"sessions": stored.sessions}}});
        stored.etag += u64::from(churn);
        Json(body).into_response()
    };
    let room_keys = |State(backups): State<Shared>,
                     Path(_): Path<String>,
                     Query(query): Query<HashMap<String, u64>>| async move {
        let backups = backups.lock().unwrap();
        match backups.versions.get(&query["version"]) {
            Some(stored) => Json(json!({"sessions": stored.sessions})).into_response(),
            None => not_found(),
        }
    };
    let room_key = |State(backups): State<Shared>,
                    Path((_, session)): Path<(String, String)>,
                    Query(query): Query<HashMap<String, u64>>| async move {
        let backups = backups.lock().unwrap();
        let stored = backups.versions.get(&query["version"]);
        match stored.and_then(|stored| stored.sessions.get(&session)) {
            Some(entry) => Json(entry.clone()).into_response(),
            None => not_found(),
        }
    };
    Router::new()
        .route("/_matrix/client/v3/room_keys/version", get(latest))
        .route(
            "/_matrix/client/v3/room_keys/version/{version}",
            get(by_version),
        )
        .route("/_matrix/client/v3/room_keys/keys", get(keys))
        .route(
            "/_matrix/client/v3/room_keys/keys/{room_id}",
            get(room_keys),
        )
        .route(
            "/_matrix/client/v3/room_keys/keys/{room_id}/{session_id}",
            get(room_key),
        )
        .fallback(|| async { not_found() })
        .with_state(backups)
}

struct Fixture {
    client: Client,
    homeserver: Homeserver,
    store: Arc<MemoryStore>,
    backups: Shared,
}

impl Fixture {
    async fn new(versions: impl IntoIterator<Item = (u64, StoredVersion)>) -> Self {
        let backups = Shared::default();
        backups.lock().unwrap().versions = versions.into_iter().collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = app(Arc::clone(&backups));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let store = Arc::new(MemoryStore::new());
        let client = Client::builder()
            .homeserver_url(url)
            .server_versions([MatrixVersion::V1_11])
            .store_config(
                StoreConfig::new(CrossProcessLockConfig::SingleProcess)
                    .crypto_store(Arc::clone(&store)),
            )
            .build()
            .await
            .unwrap();
        let session = MatrixSession {
            meta: SessionMeta {
                user_id: "@coverage:localhost".parse().unwrap(),
                device_id: "AXON".into(),
            },
            tokens: SessionTokens {
                access_token: "fixture".into(),
                refresh_token: None,
            },
        };
        client
            .matrix_auth()
            .restore_session(session, Default::default())
            .await
            .unwrap();
        client
            .encryption()
            .wait_for_e2ee_initialization_tasks()
            .await;
        let homeserver = Homeserver::new(client.clone(), HomeserverGate::for_test()).unwrap();
        Self {
            client,
            homeserver,
            store,
            backups,
        }
    }

    /// Store `key` as the one this device uses for backup `version`.
    async fn use_key(&self, key: &BackupDecryptionKey, version: &str) {
        self.store
            .save_changes(Changes {
                backup_decryption_key: Some(key.clone()),
                backup_version: Some(version.to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    async fn hold(&self, sessions: Vec<InboundGroupSession>) {
        self.store
            .save_inbound_group_sessions(sessions, None)
            .await
            .unwrap();
    }

    async fn inspect(&self) -> Inspection {
        inspect(&self.client, &self.homeserver, Arc::clone(&self.store))
            .await
            .unwrap_or_else(|error| panic!("{error:?}"))
    }
}

async fn current_revision(client: &Client) -> Result<String, Error> {
    Ok(read_versions(client).await?.revision())
}

/// A megolm session known from its first message.
pub(crate) fn session() -> InboundGroupSession {
    InboundGroupSession::new(
        Curve25519PublicKey::from(&Curve25519SecretKey::new()),
        Ed25519SecretKey::new().public_key(),
        &room(),
        &GroupSession::new(megolm::SessionConfig::version_1()).session_key(),
        SenderData::unknown(),
        None,
        EventEncryptionAlgorithm::MegolmV1AesSha2,
        None,
        false,
    )
    .unwrap()
}

/// The same session, known only from message `index` on.
async fn from_index(session: &InboundGroupSession, index: u32) -> InboundGroupSession {
    InboundGroupSession::try_from(&session.export_at_index(index).await).unwrap()
}

fn counts(version: &BackupVersionCoverage) -> [u64; 4] {
    [
        version.covered,
        version.missing,
        version.narrower,
        version.unverified,
    ]
}

#[tokio::test]
async fn no_backup_is_reported_without_a_download() {
    let fixture = Fixture::new([]).await;
    let coverage = fixture.inspect().await.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::NoBackup);
    assert_eq!(fixture.backups.lock().unwrap().downloads, 0);
}

#[tokio::test]
async fn a_backup_held_in_full_is_covered() {
    let key = BackupDecryptionKey::new();
    let (same, wider) = (session(), session());
    let version = StoredVersion::new(&key)
        .with(&key, &same)
        .await
        .with(&key, &from_index(&wider, 3).await)
        .await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![same, wider]).await;

    let inspection = fixture.inspect().await;
    assert_eq!(
        inspection.coverage.outcome(),
        BackupCoverageOutcome::Covered
    );
    assert!(inspection.coverage.complete());
    assert_eq!(counts(&inspection.coverage.versions[0]), [2, 0, 0, 0]);
    assert!(inspection.import.is_none());
}

/// The same session, as a client that recorded another sender key holds it.
async fn from_other_sender(session: &InboundGroupSession) -> InboundGroupSession {
    let mut exported = session.export().await;
    exported.sender_key = Curve25519PublicKey::from(&Curve25519SecretKey::new());
    InboundGroupSession::try_from(&exported).unwrap()
}

/// Whether a key decrypts a message depends on the ratchet, not on which
/// sender key a client recorded beside it.
#[tokio::test]
async fn a_different_recorded_sender_key_does_not_hide_coverage() {
    let key = BackupDecryptionKey::new();
    let ours = session();
    let theirs = from_other_sender(&ours).await;
    let version = StoredVersion::new(&key).with(&key, &theirs).await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![ours]).await;
    let coverage = fixture.inspect().await.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Covered);
}

#[tokio::test]
async fn missing_and_narrower_keys_are_found_imported_and_verified() {
    let key = BackupDecryptionKey::new();
    let (absent, late, wider) = (session(), session(), session());
    let version = StoredVersion::new(&key)
        .with(&key, &absent)
        .await
        .with(&key, &late)
        .await
        .with(&key, &from_index(&wider, 5).await)
        .await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    fixture
        .hold(vec![from_index(&late, 7).await, wider.clone()])
        .await;

    let mut inspection = fixture.inspect().await;
    let coverage = &inspection.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::KeysAtRisk);
    assert!(coverage.can_import());
    assert_eq!(counts(&coverage.versions[0]), [1, 1, 1, 0]);
    assert_eq!(
        coverage.versions[0].rooms,
        [BackupRoomCoverage {
            room_id: ROOM.to_owned(),
            missing: 1,
            narrower: 1,
        }]
    );
    let rooms = &inspection.import.as_ref().unwrap().rooms;
    assert_eq!(rooms, &[room()]);

    // Nothing imported yet: checking again must not claim otherwise.
    let store = || Arc::clone(&fixture.store);
    inspection.verify_import(store()).await.unwrap();
    assert_eq!(counts(&inspection.coverage.versions[0]), [1, 1, 1, 0]);

    fixture
        .client
        .encryption()
        .backups()
        .download_room_keys_for_room(&room())
        .await
        .unwrap();
    inspection.verify_import(store()).await.unwrap();
    assert_eq!(
        inspection.coverage.outcome(),
        BackupCoverageOutcome::Covered
    );
    assert_eq!(counts(&inspection.coverage.versions[0]), [3, 0, 0, 0]);
    // The import kept the local copy that was already better.
    let kept = fixture
        .store
        .get_inbound_group_session(&room(), wider.session_id())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.first_known_index(), 0);
}

/// The SDK discards a backed-up copy whose recorded sender differs, so offering
/// to import it would never help. It is still a key the reset would lose.
#[tokio::test]
async fn a_narrower_key_the_sdk_would_discard_is_at_risk_but_not_importable() {
    let key = BackupDecryptionKey::new();
    let (absent, late) = (session(), session());
    let discarded = StoredVersion::new(&key)
        .with(&key, &from_other_sender(&late).await)
        .await;
    let fixture = Fixture::new([(1, discarded.clone())]).await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![from_index(&late, 7).await]).await;

    let inspection = fixture.inspect().await;
    assert_eq!(counts(&inspection.coverage.versions[0]), [0, 0, 1, 0]);
    assert_eq!(
        inspection.coverage.outcome(),
        BackupCoverageOutcome::KeysAtRisk
    );
    assert!(!inspection.coverage.can_import());
    assert!(inspection.import.is_none());

    // With a key that can be imported beside it, only that one is offered.
    let both = discarded.with(&key, &absent).await;
    fixture.backups.lock().unwrap().versions.insert(1, both);
    let mut inspection = fixture.inspect().await;
    assert_eq!(counts(&inspection.coverage.versions[0]), [0, 1, 1, 0]);
    assert_eq!(inspection.coverage.versions[0].importable, 1);
    fixture
        .client
        .encryption()
        .backups()
        .download_room_keys_for_room(&room())
        .await
        .unwrap();
    let store = Arc::clone(&fixture.store);
    inspection.verify_import(store).await.unwrap();
    assert_eq!(counts(&inspection.coverage.versions[0]), [1, 0, 1, 0]);
    assert!(!inspection.coverage.can_import());
}

#[tokio::test]
async fn a_backup_without_a_usable_key_is_uncertain_even_if_its_metadata_matches() {
    let key = BackupDecryptionKey::new();
    let (held, absent) = (session(), session());
    let version = StoredVersion::new(&key)
        .with(&key, &held)
        .await
        .with(&key, &absent)
        .await;
    let fixture = Fixture::new([(1, version)]).await;
    // A key for some other backup is no credential for this one.
    fixture.use_key(&BackupDecryptionKey::new(), "1").await;
    fixture.hold(vec![held]).await;

    let coverage = fixture.inspect().await.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Uncertain);
    assert_eq!(coverage.versions[0].comparison, BackupComparison::Metadata);
    assert_eq!(counts(&coverage.versions[0]), [1, 1, 0, 0]);
    assert!(!coverage.can_import());
}

#[tokio::test]
async fn unusable_entries_and_entries_not_returned_are_unverified() {
    let key = BackupDecryptionKey::new();
    let (held, misfiled, foreign) = (session(), session(), session());
    let mut version = StoredVersion::new(&key)
        .with(&key, &held)
        .await
        .with(&key, &misfiled)
        .await
        .with(&BackupDecryptionKey::new(), &foreign)
        .await;
    // A valid key filed under a different session's id.
    let entry = version.sessions.remove(misfiled.session_id()).unwrap();
    version
        .sessions
        .insert(session().session_id().to_owned(), entry);
    version
        .sessions
        .insert("not-an-entry".to_owned(), json!({}));
    version.withheld = 4;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![held]).await;

    let coverage = fixture.inspect().await.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Uncertain);
    assert_eq!(counts(&coverage.versions[0]), [1, 0, 0, 3 + 4]);
}

/// Issue 1781: the SDK skipped such a key, so its messages stayed undecryptable
/// although the backup had it.
#[tokio::test]
async fn a_key_with_a_null_forwarding_chain_is_read_and_imported() {
    let key = BackupDecryptionKey::new();
    let absent = session();
    let version = StoredVersion::new(&key)
        .with_null_chain(&key, &absent)
        .await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;

    let coverage = fixture.inspect().await.coverage;
    assert_eq!(counts(&coverage.versions[0]), [0, 1, 0, 0]);
    assert!(coverage.can_import());

    fixture
        .client
        .encryption()
        .backups()
        .download_room_keys_for_room(&room())
        .await
        .unwrap();
    let imported = fixture
        .store
        .get_inbound_group_session(&room(), absent.session_id())
        .await
        .unwrap()
        .expect("the key was imported");
    assert_eq!(imported.first_known_index(), 0);
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLogs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Axon's default log filter.
fn default_filter() -> String {
    let config: axon_core::config::LogConfig = serde_json::from_str("{}").unwrap();
    config.level
}

/// What `work` logs on this thread under `filter`.
async fn logs_of(filter: &str, work: impl Future<Output = ()>) -> String {
    // A second, inert dispatcher keeps a parallel test's callsite interest
    // from hiding events from this capture.
    let _inert = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let captured = CapturedLogs::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(move || writer.clone())
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    work.await;
    drop(guard);
    let logs = captured.0.lock().unwrap().clone();
    String::from_utf8(logs).unwrap()
}

fn warnings(logs: &str) -> Vec<&str> {
    logs.lines().filter(|line| line.contains("WARN")).collect()
}

/// The default filter mutes the SDK's own backup module, where issue 1781 went
/// unnoticed. One line per room must get through it, and no line per key.
#[tokio::test]
async fn skipped_backup_keys_log_one_line_per_room_under_the_default_filter() {
    let key = BackupDecryptionKey::new();
    let other = BackupDecryptionKey::new();
    let version = StoredVersion::new(&key)
        .with(&key, &session())
        .await
        .with(&other, &session())
        .await
        .with(&other, &session())
        .await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;

    let backups = fixture.client.encryption().backups();
    let logs = logs_of(&default_filter(), async {
        backups.download_room_keys_for_room(&room()).await.unwrap();
    })
    .await;
    let lines = warnings(&logs);
    assert_eq!(lines.len(), 1, "{logs}");
    for field in [
        "Skipped room keys from the backup",
        &format!("room_id={ROOM}"),
        "skipped=2",
        "total=3",
        "first_error=",
    ] {
        assert!(lines[0].contains(field), "{field} not in {logs}");
    }
}

/// The SDK also downloads keys one at a time, as messages fail to decrypt.
#[tokio::test]
async fn skipped_backup_keys_downloaded_singly_warn_once_per_room() {
    let key = BackupDecryptionKey::new();
    let other = BackupDecryptionKey::new();
    let unreadable = [session(), session(), session()];
    let mut version = StoredVersion::new(&key);
    for session in &unreadable {
        version = version.with(&other, session).await;
    }
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;

    let backups = fixture.client.encryption().backups();
    let logs = logs_of(&default_filter(), async {
        for session in &unreadable {
            assert!(backups
                .download_room_key(&room(), session.session_id())
                .await
                .unwrap());
        }
    })
    .await;
    assert_eq!(warnings(&logs).len(), 1, "{logs}");

    // The earlier warning must not hide how many keys the room is missing.
    let logs = logs_of(&default_filter(), async {
        backups.download_room_keys_for_room(&room()).await.unwrap();
    })
    .await;
    let lines = warnings(&logs);
    assert_eq!(lines.len(), 1, "{logs}");
    assert!(lines[0].contains("skipped=3"), "{logs}");
}

/// A JSON error quotes a string that it did not expect, and here that string
/// is the whole room key.
#[tokio::test]
async fn skipped_backup_keys_do_not_put_the_key_in_the_log() {
    let key = BackupDecryptionKey::new();
    let encoded_twice = session();
    let room_key = json!(encoded_twice.to_backup().await);
    let secret = room_key["session_key"].as_str().unwrap();
    let version = StoredVersion::new(&key).with_plaintext(
        &key,
        &encoded_twice,
        &Value::String(room_key.to_string()),
    );
    for filter in [default_filter().as_str(), "matrix_sdk::encryption=debug"] {
        // A new client each time: a repeat for one key does not warn again.
        let fixture = Fixture::new([(1, version.clone())]).await;
        fixture.use_key(&key, "1").await;
        let backups = fixture.client.encryption().backups();
        let logs = logs_of(filter, async {
            backups.download_room_keys_for_room(&room()).await.unwrap();
        })
        .await;
        assert_eq!(warnings(&logs).len(), 1, "{filter}");
        assert!(
            logs.contains("Data error in the JSON at line 1"),
            "{filter}"
        );
        // No message here: a failure must not print the key either.
        assert!(!logs.contains("session_key"), "{filter}");
        assert!(!logs.contains(secret), "{filter}");
        if filter.ends_with("debug") {
            assert!(logs.contains(encoded_twice.session_id()), "{filter}");
        }
    }
}

#[tokio::test]
async fn older_versions_the_reset_would_reach_are_inspected() {
    let (old_key, key) = (BackupDecryptionKey::new(), BackupDecryptionKey::new());
    let (current, old) = (session(), session());
    let fixture = Fixture::new([
        // Version 2 was deleted.
        (1, StoredVersion::new(&old_key).with(&old_key, &old).await),
        (3, StoredVersion::new(&key).with(&key, &current).await),
    ])
    .await;
    fixture.use_key(&key, "3").await;
    fixture.hold(vec![current]).await;

    let coverage = fixture.inspect().await.coverage;
    let versions: Vec<_> = coverage
        .versions
        .iter()
        .map(|version| (version.version.as_str(), version.comparison))
        .collect();
    assert_eq!(
        versions,
        [
            ("3", BackupComparison::Decrypted),
            ("1", BackupComparison::Metadata),
        ]
    );
    assert!(coverage.versions_complete);
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Uncertain);
}

/// Synapse keeps the old version when a client starts a new, still empty one.
#[tokio::test]
async fn an_empty_version_adds_no_uncertainty_even_without_its_key() {
    let key = BackupDecryptionKey::new();
    let held = session();
    let mut foreign = StoredVersion::new(&key);
    foreign.algorithm = json!({"algorithm": "org.example.other", "auth_data": {}});
    let fixture = Fixture::new([
        (1, StoredVersion::new(&key).with(&key, &held).await),
        (2, StoredVersion::new(&BackupDecryptionKey::new())),
        (3, foreign),
    ])
    .await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![held]).await;
    let coverage = fixture.inspect().await.coverage;
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Covered);
}

#[tokio::test]
async fn versions_that_cannot_all_be_listed_leave_the_report_incomplete() {
    let key = BackupDecryptionKey::new();
    let empty = || StoredVersion::new(&key);
    let far = Fixture::new([(MAX_OLDER_VERSIONS + 2, empty())]).await;
    let broken = Fixture::new([(1, empty()), (2, empty())]).await;
    broken.backups.lock().unwrap().broken = vec![1];
    for fixture in [far, broken] {
        let coverage = fixture.inspect().await.coverage;
        assert!(!coverage.versions_complete);
        assert_eq!(coverage.outcome(), BackupCoverageOutcome::Uncertain);
    }
}

#[tokio::test]
async fn an_unsupported_algorithm_is_not_downloaded() {
    let key = BackupDecryptionKey::new();
    let mut version = StoredVersion::new(&key).with(&key, &session()).await;
    version.algorithm = json!({"algorithm": "org.example.other", "auth_data": {}});
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    let coverage = fixture.inspect().await.coverage;
    assert_eq!(
        coverage.versions[0].comparison,
        BackupComparison::None(BackupUnreadable::UnsupportedAlgorithm)
    );
    assert_eq!(counts(&coverage.versions[0]), [0, 0, 0, 1]);
    assert_eq!(coverage.outcome(), BackupCoverageOutcome::Uncertain);
    assert_eq!(fixture.backups.lock().unwrap().downloads, 0);
}

#[tokio::test]
async fn a_backup_changing_under_the_read_is_read_again_then_given_up() {
    let key = BackupDecryptionKey::new();
    let held = session();
    let version = StoredVersion::new(&key).with(&key, &held).await;
    let fixture = Fixture::new([(1, version)]).await;
    fixture.use_key(&key, "1").await;
    fixture.hold(vec![held]).await;

    fixture.backups.lock().unwrap().churn = 1;
    let settled = fixture.inspect().await.coverage;
    assert_eq!(settled.outcome(), BackupCoverageOutcome::Covered);
    // The revision belongs to the contents that were compared.
    assert_eq!(
        settled.revision,
        current_revision(&fixture.client).await.unwrap()
    );

    fixture.backups.lock().unwrap().churn = READ_ATTEMPTS;
    let coverage = fixture.inspect().await.coverage;
    assert_eq!(
        coverage.versions[0].comparison,
        BackupComparison::None(BackupUnreadable::Changed)
    );
}

#[tokio::test]
async fn any_change_to_the_backups_changes_the_revision() {
    let key = BackupDecryptionKey::new();
    let fixture = Fixture::new([(1, StoredVersion::new(&key))]).await;
    let mut seen = vec![fixture.inspect().await.coverage.revision];
    assert_eq!(seen[0], current_revision(&fixture.client).await.unwrap());
    let new_key = BackupDecryptionKey::new();
    let changes: [&dyn Fn(&mut Backups); 4] = [
        &|backups| backups.versions.get_mut(&1).unwrap().etag += 1,
        &|backups| {
            backups.versions.get_mut(&1).unwrap().algorithm = StoredVersion::new(&new_key).algorithm
        },
        &|backups| {
            backups.versions.insert(2, StoredVersion::new(&key));
        },
        &|backups| backups.versions.clear(),
    ];
    for change in changes {
        change(&mut fixture.backups.lock().unwrap());
        let revision = current_revision(&fixture.client).await.unwrap();
        assert!(!seen.contains(&revision));
        seen.push(revision);
    }
}

/// The download limit is a parameter, so the refusal can be tested small.
#[tokio::test]
async fn a_body_over_the_limit_is_refused() {
    let key = BackupDecryptionKey::new();
    let version = StoredVersion::new(&key).with(&key, &session()).await;
    let fixture = Fixture::new([(1, version)]).await;
    let mut info = read_version(&fixture.client, "1".to_owned())
        .await
        .unwrap()
        .unwrap();
    let result = download(
        &fixture.client,
        &fixture.homeserver,
        &mut info,
        &Budget::new(64),
    )
    .await;
    assert!(matches!(
        result,
        Err(Failure::Unreadable(BackupUnreadable::TooLarge))
    ));
}

/// Another client can upload a key, or start a new version, while the older
/// versions are being read.
#[tokio::test]
async fn a_change_during_the_search_for_older_versions_is_noticed() {
    let key = BackupDecryptionKey::new();
    let new_version = StoredVersion::new(&key);
    let changes: [Change; 2] = [
        Box::new(|versions| versions.get_mut(&2).unwrap().etag += 1),
        Box::new(|versions| {
            versions.insert(3, new_version);
        }),
    ];
    for change in changes {
        let fixture = Fixture::new([(2, StoredVersion::new(&key))]).await;
        let reviewed = current_revision(&fixture.client).await.unwrap();
        check_revision(&fixture.client, &reviewed).await.unwrap();
        fixture.backups.lock().unwrap().on_probe = Some(change);
        assert!(matches!(
            check_revision(&fixture.client, &reviewed).await,
            Err(Error::BackupChanged)
        ));
    }
}

#[tokio::test]
async fn a_failed_read_is_not_reported_as_a_change() {
    let key = BackupDecryptionKey::new();
    let empty = || StoredVersion::new(&key);
    let fixture = Fixture::new([(1, empty()), (2, empty())]).await;
    let whole = current_revision(&fixture.client).await.unwrap();
    for broken in [1, 2] {
        fixture.backups.lock().unwrap().broken = vec![broken];
        assert!(matches!(
            check_revision(&fixture.client, &whole).await,
            Err(Error::BackupCheckFailed)
        ));
    }
    // A version that never answers must not block a reset for good.
    fixture.backups.lock().unwrap().broken = vec![1];
    let partial = current_revision(&fixture.client).await.unwrap();
    check_revision(&fixture.client, &partial).await.unwrap();
    // Once it answers, the longer list is no evidence of a change either.
    fixture.backups.lock().unwrap().broken = vec![];
    assert!(matches!(
        check_revision(&fixture.client, &partial).await,
        Err(Error::BackupCheckFailed)
    ));
}

#[tokio::test]
async fn discarded_downloads_count_toward_the_byte_budget() {
    let key = BackupDecryptionKey::new();
    let held = session();
    let version = StoredVersion::new(&key).with(&key, &held).await;
    let size = json!({"rooms": {(ROOM): {"sessions": version.sessions}}})
        .to_string()
        .len();
    let fixture = Fixture::new([(1, version.clone()), (2, version)]).await;
    fixture.use_key(&key, "2").await;
    fixture.hold(vec![held]).await;
    let comparisons = |max_bytes| {
        let store = Arc::clone(&fixture.store);
        let fixture = &fixture;
        async move {
            let inspection =
                inspect_within(&fixture.client, &fixture.homeserver, store, max_bytes).await;
            let versions = inspection
                .unwrap_or_else(|error| panic!("{error:?}"))
                .coverage
                .versions;
            versions
                .iter()
                .map(|version| version.comparison)
                .collect::<Vec<_>>()
        }
    };
    let two = size * 2 + size / 2;
    assert_eq!(comparisons(two).await, [BackupComparison::Decrypted; 2]);

    // The first body is discarded, and its retry uses the rest.
    fixture.backups.lock().unwrap().churn = 1;
    assert_eq!(
        comparisons(two).await,
        [
            BackupComparison::Decrypted,
            BackupComparison::None(BackupUnreadable::TooLarge),
        ]
    );
    // No room for the retry either.
    fixture.backups.lock().unwrap().churn = 1;
    assert_eq!(
        comparisons(size + size / 2).await,
        [
            BackupComparison::None(BackupUnreadable::Changed),
            BackupComparison::None(BackupUnreadable::TooLarge),
        ]
    );
}
