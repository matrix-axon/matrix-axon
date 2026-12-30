//! Compares the homeserver's room-key backups with the local crypto store
//! (ADR 0152, amendment of 2026-12-30).
//!
//! `Recovery::reset_identity` deletes the current backup version again and
//! again until the homeserver has none left, so older versions go too. This
//! module finds those versions, reads each one whole, and compares every
//! session with Axon's copy. It writes nothing.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axon_core::backup_coverage::{
    BackupComparison, BackupCoverage, BackupRoomCoverage, BackupUnreadable, BackupVersionCoverage,
};
use axon_core::encryption_recovery::EncryptionRecoveryError as Error;
use futures_util::{stream, StreamExt};
use matrix_sdk::{
    config::RequestConfig,
    ruma::{
        api::{
            client::backup::{
                get_backup_info, get_latest_backup_info, BackupAlgorithm, KeyBackupData,
            },
            error::ErrorKind,
        },
        serde::Raw,
        OwnedRoomId, RoomId,
    },
    Client, HttpError,
};
use matrix_sdk_base::crypto::{
    olm::{ExportedRoomKey, InboundGroupSession},
    store::{types::BackupDecryptionKey, CryptoStore},
    vodozemac::megolm,
};
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use sha2::Digest;
use tokio::time::{timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use crate::acquisition::{Get, Homeserver, NoAnswer, Reply};

/// Bound on finding, reading and comparing every version.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound on comparing a version again after an import. It downloads nothing.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on one version's metadata read, SDK retries included.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);
/// Bound on downloading one version's keys.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(90);
/// The most key data one report downloads, over all versions and attempts. An entry is roughly
/// 1 KiB, so this is on the order of 100,000 keys.
const MAX_BACKUP_BYTES: usize = 128 * 1024 * 1024;
/// How far below the current version to look for older ones.
const MAX_OLDER_VERSIONS: u64 = 50;
/// How many of them to read at once.
const VERSION_READS: usize = 5;
/// How often to read a version that changes while it is being read.
const READ_ATTEMPTS: usize = 2;
/// Rooms named in a report, per version.
const MAX_REPORTED_ROOMS: usize = 100;
/// Marks the revision of a report that could not read every version.
const PARTIAL: &str = "partial-";

/// One backup version's metadata. All of it goes into the revision.
#[derive(Debug, Clone, PartialEq)]
struct VersionInfo {
    version: String,
    count: u64,
    etag: String,
    /// Algorithm and `auth_data`, which can change without a new etag.
    algorithm: Value,
}

impl VersionInfo {
    fn new<T>(version: String, count: u64, etag: String, algorithm: &Raw<T>) -> Self {
        Self {
            version,
            count,
            etag,
            algorithm: serde_json::from_str(algorithm.json().get()).unwrap_or(Value::Null),
        }
    }

    /// The version's public key, or `None` for an algorithm Axon cannot read.
    fn public_key(&self) -> Option<String> {
        match BackupAlgorithm::deserialize(&self.algorithm).ok()? {
            BackupAlgorithm::MegolmBackupV1Curve25519AesSha2(auth) => {
                Some(auth.public_key.encode())
            }
            _ => None,
        }
    }
}

/// The versions a reset would delete, newest first.
struct Versions {
    list: Vec<VersionInfo>,
    complete: bool,
    /// Whether `complete` is false because a read failed, so that another
    /// attempt can give a different list for the same backups.
    failed: bool,
}

impl Versions {
    fn none() -> Self {
        Self {
            list: Vec::new(),
            complete: true,
            failed: false,
        }
    }

    fn revision(&self) -> String {
        let versions: Vec<_> = self
            .list
            .iter()
            .map(|info| (&info.version, info.count, &info.etag, &info.algorithm))
            .collect();
        let canonical = serde_json::json!([self.complete, versions]).to_string();
        let partial = if self.failed { PARTIAL } else { "" };
        format!("{partial}{:x}", sha2::Sha256::digest(canonical))
    }
}

/// Check that the backups are still those of the report that gave `expected`.
/// A failed read is no evidence of a change, whether it fails now or failed for
/// the report.
pub(crate) async fn check_revision(client: &Client, expected: &str) -> Result<(), Error> {
    let versions = read_versions(client)
        .await
        .map_err(|_| Error::BackupCheckFailed)?;
    if versions.revision() == expected {
        Ok(())
    } else if versions.failed || expected.starts_with(PARTIAL) {
        Err(Error::BackupCheckFailed)
    } else {
        Err(Error::BackupChanged)
    }
}

fn request_config() -> RequestConfig {
    RequestConfig::new()
        .retry_limit(2)
        .timeout(Duration::from_secs(10))
}

/// `None` means the homeserver positively has no such version.
fn found<T>(result: Result<T, HttpError>) -> Result<Option<T>, Error> {
    match result {
        Ok(response) => Ok(Some(response)),
        Err(error) if error.client_api_error_kind() == Some(&ErrorKind::NotFound) => Ok(None),
        Err(_) => Err(Error::Upstream),
    }
}

async fn read_version(client: &Client, version: String) -> Result<Option<VersionInfo>, Error> {
    let request = client
        .send(get_backup_info::v3::Request::new(version))
        .with_request_config(request_config());
    let response = timeout(VERSION_TIMEOUT, request)
        .await
        .map_err(|_| Error::Upstream)?;
    Ok(found(response)?
        .map(|info| VersionInfo::new(info.version, info.count.into(), info.etag, &info.algorithm)))
}

async fn read_latest(client: &Client) -> Result<Option<VersionInfo>, Error> {
    let request = client
        .send(get_latest_backup_info::v3::Request::new())
        .with_request_config(request_config());
    let response = timeout(VERSION_TIMEOUT, request)
        .await
        .map_err(|_| Error::Upstream)?;
    Ok(found(response)?
        .map(|info| VersionInfo::new(info.version, info.count.into(), info.etag, &info.algorithm)))
}

/// Find the current version and the older ones a reset would reach after it.
///
/// No endpoint lists them. Synapse numbers an account's versions from 1 and
/// answers 404 for a deleted one, so trying every lower number finds them all.
/// Where the versions are not such numbers, or there are too many to try, the
/// list is marked incomplete.
async fn read_versions(client: &Client) -> Result<Versions, Error> {
    let Some(current) = read_latest(client).await? else {
        return Ok(Versions::none());
    };
    let number = current
        .version
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0 && number.to_string() == current.version);
    let mut versions = Versions {
        list: vec![current],
        complete: number.is_some_and(|number| number - 1 <= MAX_OLDER_VERSIONS),
        failed: false,
    };
    let Some(number) = number.filter(|number| *number > 1) else {
        return Ok(versions);
    };
    let mut older = stream::iter((1..number).rev().take(MAX_OLDER_VERSIONS as usize))
        .map(|older| read_version(client, older.to_string()))
        .buffered(VERSION_READS);
    while let Some(read) = older.next().await {
        match read {
            Ok(Some(info)) => versions.list.push(info),
            Ok(None) => {}
            // One failure is enough to make the list incomplete. Do not keep
            // asking a homeserver that is not answering.
            Err(_) => {
                versions.complete = false;
                versions.failed = true;
                break;
            }
        }
    }
    drop(older);
    // Clients upload keys only to the current version, and one may have done
    // so, or started a new version, during the reads above. Read it last.
    let Some(latest) = read_latest(client).await? else {
        return Ok(Versions::none());
    };
    if latest.version == versions.list[0].version {
        versions.list[0] = latest;
    } else {
        versions.list.retain(|info| info.version != latest.version);
        versions.list.insert(0, latest);
        versions.complete = false;
    }
    Ok(versions)
}

/// A finished inspection, with what an import needs to act on it.
pub(crate) struct Inspection {
    pub(crate) coverage: BackupCoverage,
    pub(crate) import: Option<ImportTarget>,
}

/// The version Axon can import from, as it was inspected.
pub(crate) struct ImportTarget {
    index: usize,
    body: Arc<Vec<u8>>,
    key: BackupDecryptionKey,
    /// Every room with keys the import can bring in.
    pub(crate) rooms: Vec<OwnedRoomId>,
}

impl Inspection {
    /// Compare the inspected backup contents again after an import.
    pub(crate) async fn verify_import<S: CryptoStore + 'static>(
        &mut self,
        store: Arc<S>,
    ) -> Result<(), Error> {
        let Some(target) = &self.import else {
            return Ok(());
        };
        let again = compare(Arc::clone(&target.body), Some(target.key.clone()), store);
        let tally = timeout(VERIFY_TIMEOUT, again)
            .await
            .map_err(|_| Error::Internal)?
            .map_err(|_| Error::Internal)?;
        tally.fill(&mut self.coverage.versions[target.index], true);
        Ok(())
    }
}

/// Inspect every version. Dropping the future stops the work.
pub(crate) async fn inspect<S: CryptoStore + 'static>(
    client: &Client,
    homeserver: &Homeserver,
    store: Arc<S>,
) -> Result<Inspection, Error> {
    inspect_within(client, homeserver, store, MAX_BACKUP_BYTES).await
}

async fn inspect_within<S: CryptoStore + 'static>(
    client: &Client,
    homeserver: &Homeserver,
    store: Arc<S>,
    max_bytes: usize,
) -> Result<Inspection, Error> {
    let deadline = Instant::now() + INSPECT_TIMEOUT;
    let mut versions = timeout_at(deadline, read_versions(client))
        .await
        .map_err(|_| Error::Upstream)??;
    let keys = store.load_backup_keys().await.map_err(|error| {
        tracing::error!(?error, "could not load the local backup key");
        Error::Internal
    })?;
    let budget = Budget::new(max_bytes);
    let mut coverage = Vec::with_capacity(versions.list.len());
    let mut import = None;
    for (index, info) in versions.list.iter_mut().enumerate() {
        let public_key = info.public_key();
        let key = keys.decryption_key.as_ref().filter(|key| {
            public_key.as_deref() == Some(key.megolm_v1_public_key().to_base64().as_str())
        });
        // The SDK's import reads the version stored next to the key.
        let can_import = key.is_some() && keys.backup_version.as_ref() == Some(&info.version);
        let read = async {
            if info.count > 0 && public_key.is_none() {
                return Err(Failure::Unreadable(BackupUnreadable::UnsupportedAlgorithm));
            }
            let body = Arc::new(download(client, homeserver, info, &budget).await?);
            let tally = compare(Arc::clone(&body), key.cloned(), Arc::clone(&store)).await?;
            Ok((body, tally))
        };
        let read = timeout_at(deadline, read)
            .await
            .unwrap_or(Err(Failure::Unreadable(BackupUnreadable::TimedOut)));
        let mut version = BackupVersionCoverage {
            version: info.version.clone(),
            total: info.count,
            // An empty version has nothing left to compare.
            comparison: if key.is_some() || info.count == 0 {
                BackupComparison::Decrypted
            } else {
                BackupComparison::Metadata
            },
            covered: 0,
            missing: 0,
            narrower: 0,
            unverified: 0,
            importable: 0,
            rooms: Vec::new(),
        };
        match read {
            Ok((body, tally)) => {
                tally.fill(&mut version, can_import);
                if let Some(key) = key.filter(|_| version.importable > 0) {
                    import = Some(ImportTarget {
                        index,
                        body,
                        key: key.clone(),
                        rooms: tally
                            .rooms
                            .iter()
                            .filter(|(_, room)| room.importable() > 0)
                            .filter_map(|(room_id, _)| RoomId::parse(room_id).ok())
                            .collect(),
                    });
                }
            }
            Err(Failure::Unreadable(reason)) => {
                tracing::warn!(version = %info.version, ?reason, "key backup version not inspected");
                version.comparison = BackupComparison::None(reason);
                version.unverified = info.count;
            }
            Err(Failure::Internal) => return Err(Error::Internal),
        }
        coverage.push(version);
    }
    Ok(Inspection {
        coverage: BackupCoverage {
            // After the reads: a version read again carries its newer etag.
            revision: versions.revision(),
            versions_complete: versions.complete,
            versions: coverage,
        },
        import,
    })
}

enum Failure {
    Unreadable(BackupUnreadable),
    Internal,
}

/// What one inspection may still download. Bytes count as they arrive, so a
/// body that is then discarded is paid for too.
struct Budget {
    max_bytes: usize,
    received: AtomicUsize,
}

impl Budget {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            received: AtomicUsize::new(0),
        }
    }

    fn left(&self) -> usize {
        self.max_bytes
            .saturating_sub(self.received.load(Ordering::Relaxed))
    }
}

/// Download one version's keys between two reads of its metadata that agree,
/// so the body belongs to the etag in the revision.
async fn download(
    client: &Client,
    homeserver: &Homeserver,
    info: &mut VersionInfo,
    budget: &Budget,
) -> Result<Vec<u8>, Failure> {
    if info.count == 0 {
        return Ok(br#"{"rooms":{}}"#.to_vec());
    }
    let mut reason = BackupUnreadable::Changed;
    for attempt in 0..READ_ATTEMPTS {
        let version = info.version.clone();
        let reply = homeserver
            .get_interactive(
                Get {
                    version: "v3",
                    segments: &["room_keys", "keys"],
                    query: &[("version", &version)],
                    body_limit: Some(budget.left()),
                    timeout: DOWNLOAD_TIMEOUT,
                },
                &budget.received,
            )
            .await;
        // Also after a failure: this SDK request renews an expired token,
        // which the raw download cannot do.
        let current = read_version(client, version)
            .await
            .map_err(|_| Failure::Unreadable(BackupUnreadable::ReadFailed))?
            .ok_or(Failure::Unreadable(BackupUnreadable::Changed))?;
        let unchanged = current == *info;
        *info = current;
        match reply {
            Reply::Ok(body) if unchanged => return Ok(body),
            Reply::Ok(_) => reason = BackupUnreadable::Changed,
            Reply::TooLarge if attempt == 0 => {
                return Err(Failure::Unreadable(BackupUnreadable::TooLarge));
            }
            // It fitted before the first attempt used up the budget.
            Reply::TooLarge => return Err(Failure::Unreadable(reason)),
            Reply::Failed(NoAnswer::Timeout) => {
                return Err(Failure::Unreadable(BackupUnreadable::TimedOut));
            }
            Reply::Status { .. } | Reply::Failed(_) => reason = BackupUnreadable::ReadFailed,
        }
    }
    Err(Failure::Unreadable(reason))
}

#[derive(Debug, Default)]
struct Tally {
    covered: u64,
    unverified: u64,
    /// Rooms with missing or narrower keys.
    rooms: BTreeMap<String, RoomTally>,
}

#[derive(Debug, Default)]
struct RoomTally {
    missing: u64,
    narrower: u64,
    /// How many of `narrower` the SDK would discard on import.
    unmergeable: u64,
}

impl RoomTally {
    fn importable(&self) -> u64 {
        self.missing + self.narrower - self.unmergeable
    }
}

impl Tally {
    fn room(&mut self, room_id: &str) -> &mut RoomTally {
        self.rooms.entry(room_id.to_owned()).or_default()
    }

    fn fill(&self, version: &mut BackupVersionCoverage, can_import: bool) {
        version.covered = self.covered;
        version.missing = self.rooms.values().map(|room| room.missing).sum();
        version.narrower = self.rooms.values().map(|room| room.narrower).sum();
        version.importable = if can_import {
            self.rooms.values().map(RoomTally::importable).sum()
        } else {
            0
        };
        let read = version.covered + version.missing + version.narrower + self.unverified;
        version.unverified = self.unverified + version.total.saturating_sub(read);
        version.rooms = self
            .rooms
            .iter()
            .map(|(room_id, room)| BackupRoomCoverage {
                room_id: room_id.clone(),
                missing: room.missing,
                narrower: room.narrower,
            })
            .collect();
        version
            .rooms
            .sort_by_key(|room| std::cmp::Reverse(room.missing + room.narrower));
        version.rooms.truncate(MAX_REPORTED_ROOMS);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Coverage {
    Covered,
    Missing,
    Narrower,
    /// Narrower, and the SDK would discard the backed-up copy on import.
    Unmergeable,
    Unverified,
}

// Borrowed, so a large body is held once and each entry is parsed on its own.
#[derive(Deserialize)]
struct Keys<'a> {
    #[serde(borrow)]
    rooms: BTreeMap<String, RoomKeys<'a>>,
}

#[derive(Deserialize)]
struct RoomKeys<'a> {
    #[serde(borrow)]
    sessions: BTreeMap<String, &'a RawValue>,
}

/// Compare a downloaded version with `store`, on a blocking thread: a large
/// backup is seconds of decryption. Dropping the future stops the thread at
/// the next session, so it cannot keep a retired client's store open for long.
async fn compare<S: CryptoStore + 'static>(
    body: Arc<Vec<u8>>,
    key: Option<BackupDecryptionKey>,
    store: Arc<S>,
) -> Result<Tally, Failure> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let keys: Keys<'_> = serde_json::from_slice(&body)
            .map_err(|_| Failure::Unreadable(BackupUnreadable::ReadFailed))?;
        let mut tally = Tally::default();
        for (room_id, entries) in &keys.rooms {
            let Ok(room) = RoomId::parse(room_id) else {
                tally.unverified += entries.sessions.len() as u64;
                continue;
            };
            // One room at a time keeps the unpickled sessions bounded.
            let local: HashMap<String, InboundGroupSession> = runtime
                .block_on(store.get_inbound_group_sessions_by_room_id(&room))
                .map_err(|_| Failure::Internal)?
                .into_iter()
                .map(|session| (session.session_id().to_owned(), session))
                .collect();
            for (session_id, entry) in &entries.sessions {
                if cancel.is_cancelled() {
                    return Err(Failure::Internal);
                }
                let local = local.get(session_id);
                let coverage = match &key {
                    Some(key) => {
                        runtime.block_on(compare_decrypted(&room, session_id, entry, key, local))
                    }
                    None => compare_metadata(entry, local),
                };
                match coverage {
                    Coverage::Covered => tally.covered += 1,
                    Coverage::Unverified => tally.unverified += 1,
                    Coverage::Missing => tally.room(room_id).missing += 1,
                    Coverage::Narrower => tally.room(room_id).narrower += 1,
                    Coverage::Unmergeable => {
                        let room = tally.room(room_id);
                        room.narrower += 1;
                        room.unmergeable += 1;
                    }
                }
            }
        }
        Ok(tally)
    })
    .await
    .map_err(|_| Failure::Internal)?
}

fn compare_metadata(entry: &RawValue, local: Option<&InboundGroupSession>) -> Coverage {
    let Ok(entry) = serde_json::from_str::<KeyBackupData>(entry.get()) else {
        return Coverage::Unverified;
    };
    match local {
        None => Coverage::Missing,
        Some(local)
            if u64::from(local.first_known_index()) <= u64::from(entry.first_message_index) =>
        {
            Coverage::Covered
        }
        Some(_) => Coverage::Narrower,
    }
}

async fn compare_decrypted(
    room_id: &RoomId,
    session_id: &str,
    entry: &RawValue,
    key: &BackupDecryptionKey,
    local: Option<&InboundGroupSession>,
) -> Coverage {
    let Some(backup) = open_entry(room_id, session_id, entry, key) else {
        return Coverage::Unverified;
    };
    let Some(local) = local else {
        return Coverage::Missing;
    };
    // The SDK's `compare_ratchet` also needs equal sender keys, which another
    // client may have recorded differently. Whether a key decrypts a message
    // depends on the ratchet alone, so compare both at the later index.
    let index = local.first_known_index().max(backup.first_known_index());
    let ours = local.export_at_index(index).await.session_key.to_base64();
    let theirs = backup.export_at_index(index).await.session_key.to_base64();
    if ours != theirs {
        Coverage::Unverified
    } else if local.first_known_index() <= backup.first_known_index() {
        Coverage::Covered
    } else if backup.compare_ratchet(local).await == megolm::SessionOrdering::Unconnected {
        Coverage::Unmergeable
    } else {
        Coverage::Narrower
    }
}

/// Decrypt one entry and check that it is the session it is filed under. Its
/// own first message index is used, not the unencrypted one beside it.
fn open_entry(
    room_id: &RoomId,
    session_id: &str,
    entry: &RawValue,
    key: &BackupDecryptionKey,
) -> Option<InboundGroupSession> {
    let entry: KeyBackupData = serde_json::from_str(entry.get()).ok()?;
    let room_key = key.decrypt_session_data(entry.session_data).ok()?;
    let actual = megolm::InboundGroupSession::import(
        &room_key.session_key,
        megolm::SessionConfig::version_1(),
    );
    if actual.session_id() != session_id {
        return None;
    }
    let exported = ExportedRoomKey::from_backed_up_room_key(
        room_id.to_owned(),
        session_id.to_owned(),
        room_key,
    );
    InboundGroupSession::try_from(&exported).ok()
}

#[cfg(test)]
pub(crate) mod tests;
