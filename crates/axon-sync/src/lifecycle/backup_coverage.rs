//! The backup coverage preflight and the import it can offer (ADR 0152,
//! amendment of 2026-12-30). The comparison itself is in
//! [`crate::backup_coverage`].

use std::time::Duration;

use axon_core::backup_coverage::{BackupCoverage, BackupImport};
use axon_core::encryption_recovery::EncryptionRecoveryError as Error;
use matrix_sdk::Client;
use tokio::time::{timeout_at, Instant};
use tracing::Instrument;
use uuid::Uuid;

use super::AccountLifecycle;
use crate::acquisition::Homeserver;
use crate::backup_coverage::{inspect, Inspection};
use crate::homeserver_gate::Caller;
use crate::manager::ClientRequest;
use crate::redecrypt::{download_backup_keys, BackupSource};

/// Bound on downloading every affected room's keys. Rooms not reached are
/// reported as failed, and a second import picks them up.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

impl AccountLifecycle {
    /// Compare the backups a reset would delete with the local crypto store.
    /// Logout, or dropping the future, ends the read.
    pub async fn backup_coverage(&self, account_id: Uuid) -> Result<BackupCoverage, Error> {
        self.read_backup_coverage(account_id)
            .instrument(tracing::info_span!("backup_coverage", %account_id))
            .await
    }

    async fn read_backup_coverage(&self, account_id: Uuid) -> Result<BackupCoverage, Error> {
        let _permit = self
            .backup_reads
            .try_acquire()
            .map_err(|_| Error::AccountBusy)?;
        let (client, identity) = self.acquire_for_recovery(account_id).await?;
        // Like a manual re-decryption: a long read must not hold up logout.
        let cancel = self
            .account_task_cancel(account_id)
            .unwrap_or_else(|| self.cancel.clone());
        drop(identity);
        let inspection = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Error::AccountInactive),
            result = self.inspect_backups(&client) => result?,
        };
        log_coverage(&inspection.coverage);
        Ok(inspection.coverage)
    }

    /// Import the missing and narrower keys from the backup this device can
    /// decrypt, then compare the same backup contents again. The task owns the
    /// work, so a dropped request does not cut an import short. Logout, deletion,
    /// a client restart and shutdown do, and are not held up by it.
    pub async fn import_backup(&self, account_id: Uuid) -> Result<BackupImport, Error> {
        let lifecycle = self.clone();
        self.tracker
            .spawn(
                async move { lifecycle.import_backup_keys(account_id).await }
                    .instrument(tracing::info_span!("import_backup", %account_id)),
            )
            .await
            .map_err(|_| Error::Internal)?
    }

    async fn import_backup_keys(&self, account_id: Uuid) -> Result<BackupImport, Error> {
        let _permit = self
            .backup_reads
            .try_acquire()
            .map_err(|_| Error::AccountBusy)?;
        // Registered before the identity lock, so that whatever waits for the
        // lock can end the import first.
        let cancel = self.cancel.child_token();
        self.matrix_oauth_grants
            .set_backup_import(account_id, cancel.clone());
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::info!("key backup import interrupted");
                // Not `AccountInactive`: a client restart ends it too.
                Err(Error::AccountBusy)
            }
            result = self.import_missing_keys(account_id) => result,
        }
    }

    /// Dropping the future is safe: the SDK stores each room's keys at once.
    async fn import_missing_keys(&self, account_id: Uuid) -> Result<BackupImport, Error> {
        // Held to the end, so a reset cannot delete the backup mid-import.
        let (client, _identity) = self.acquire_for_recovery(account_id).await?;
        let mut inspection = self.inspect_backups(&client).await?;
        let importable = importable_keys(&inspection.coverage);

        if let Some(target) = &inspection.import {
            let gate = self.manager.homeserver_gate(&client);
            let source = BackupSource {
                gate: &gate,
                caller: Caller::Interactive,
            };
            let deadline = Instant::now() + IMPORT_TIMEOUT;
            for (done, room_id) in target.rooms.iter().enumerate() {
                // The SDK keeps the better copy of each session and publishes
                // what it stored, which retries the room's undecrypted events.
                let download = download_backup_keys(&client, source, room_id);
                match timeout_at(deadline, download).await {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => {
                        tracing::warn!(%room_id, %error, "could not import a room's backed-up keys");
                    }
                    Ok(Err(_)) => {
                        tracing::warn!(%room_id, "importing a room's backed-up keys timed out");
                    }
                    Err(_) => {
                        tracing::warn!(
                            rooms_done = done,
                            rooms = target.rooms.len(),
                            "key backup import reached its deadline"
                        );
                        break;
                    }
                }
            }
            let store = client
                .account_client()
                .shared_crypto_store()
                .ok_or(Error::Internal)?;
            inspection.verify_import(store).await?;
        }

        let failed = importable_keys(&inspection.coverage);
        let imported = importable.saturating_sub(failed);
        tracing::info!(imported, failed, "key backup import finished");
        log_coverage(&inspection.coverage);
        Ok(BackupImport {
            imported,
            failed,
            coverage: inspection.coverage,
        })
    }

    async fn inspect_backups(&self, client: &ClientRequest<Client>) -> Result<Inspection, Error> {
        let homeserver =
            Homeserver::new(Client::clone(client), self.manager.homeserver_gate(client)).map_err(
                |error| {
                    tracing::error!(%error, "could not build the key backup HTTP client");
                    Error::Internal
                },
            )?;
        let store = client
            .account_client()
            .shared_crypto_store()
            .ok_or(Error::Internal)?;
        inspect(client, &homeserver, store).await
    }
}

fn importable_keys(coverage: &BackupCoverage) -> u64 {
    coverage
        .versions
        .iter()
        .map(|version| version.importable)
        .sum()
}

fn log_coverage(coverage: &BackupCoverage) {
    for version in &coverage.versions {
        tracing::info!(
            version = %version.version,
            comparison = ?version.comparison,
            total = version.total,
            covered = version.covered,
            missing = version.missing,
            narrower = version.narrower,
            unverified = version.unverified,
            "compared a key backup version with local keys"
        );
    }
    tracing::info!(
        outcome = ?coverage.outcome(),
        versions = coverage.versions.len(),
        versions_complete = coverage.versions_complete,
        "key backup coverage read"
    );
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use axon_core::backup_coverage::BackupCoverageOutcome;
    use axon_core::encryption_recovery::{
        EncryptionRecoveryCommand as Command, EncryptionRecoveryResult as Outcome,
    };
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::Json;
    use matrix_sdk_base::crypto::store::{types::BackupDecryptionKey, types::Changes, CryptoStore};
    use serde_json::json;
    use tokio::time::timeout;

    use super::*;
    use crate::backup_coverage::tests::{app, session, Shared, StoredVersion};

    fn versions() -> axum::routing::MethodRouter {
        get(|| async {
            Json(json!({
                "versions": ["v1.11"],
                "unstable_features": {"org.matrix.simplified_msc3575": true}
            }))
        })
    }

    /// An active account on `homeserver` that uses `key` for backup version 1.
    async fn connect(
        lifecycle: &AccountLifecycle,
        user_id: &str,
        homeserver: axum::Router,
        key: BackupDecryptionKey,
    ) -> (Uuid, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, homeserver).await.unwrap() });
        let account = lifecycle.store.upsert_account(user_id, &url).await.unwrap();
        let account_id = account.account_id;
        lifecycle
            .store
            .set_account_matrix_session(account_id, "AXON", "fixture", "test-key")
            .await
            .unwrap();
        let client = lifecycle.manager.get_or_connect(account_id).await.unwrap();
        let changes = Changes {
            backup_decryption_key: Some(key),
            backup_version: Some("1".to_owned()),
            ..Default::default()
        };
        let store = client.account_client().shared_crypto_store().unwrap();
        store.save_changes(changes).await.unwrap();
        (account_id, server)
    }

    /// An import holds the identity lock, which logout and deletion need.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn logout_and_shutdown_interrupt_an_import() {
        for shutdown in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let lifecycle = super::super::tests::lifecycle_with(axon_core::SyncConfig {
                data_dir: dir.path().to_owned(),
                store_key: Some("test-key".to_owned()),
                ..axon_core::SyncConfig::default()
            })
            .await;
            let key = BackupDecryptionKey::new();
            let backups = Shared::default();
            let version = StoredVersion::new(&key).with(&key, &session()).await;
            backups.lock().unwrap().versions.insert(1, version);
            backups.lock().unwrap().stalled = true;
            let homeserver =
                app(Arc::clone(&backups)).route("/_matrix/client/versions", versions());
            let user_id = format!("@import-{}:localhost", Uuid::new_v4());
            let (account_id, server) = connect(&lifecycle, &user_id, homeserver, key).await;

            let importer = lifecycle.clone();
            let import = tokio::spawn(async move { importer.import_backup(account_id).await });
            let bound = Duration::from_secs(10);
            timeout(bound, async {
                while backups.lock().unwrap().downloads == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the import reaches the download");
            if shutdown {
                lifecycle.cancel.cancel();
            } else {
                timeout(bound, lifecycle.logout(account_id))
                    .await
                    .expect("logout does not wait for the import")
                    .unwrap();
            }
            let result = timeout(bound, import)
                .await
                .expect("the import ends")
                .unwrap();
            assert!(matches!(result, Err(Error::AccountBusy)));

            lifecycle.delete(account_id).await.unwrap();
            server.abort();
        }
    }

    /// Check, import, then a reset tied to the report, through the real client
    /// slot and SQLite stores.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_reset_is_refused_at_every_step_once_the_backup_changes() {
        let dir = tempfile::tempdir().unwrap();
        let lifecycle = super::super::tests::lifecycle_with(axon_core::SyncConfig {
            data_dir: dir.path().to_owned(),
            store_key: Some("test-key".to_owned()),
            ..axon_core::SyncConfig::default()
        })
        .await;
        let user_id = format!("@coverage-{}:localhost", Uuid::new_v4());

        let key = BackupDecryptionKey::new();
        let backups = Shared::default();
        let version = StoredVersion::new(&key).with(&key, &session()).await;
        backups.lock().unwrap().versions.insert(1, version);
        let bump = || {
            let mut backups = backups.lock().unwrap();
            backups.versions.get_mut(&1).unwrap().etag += 1;
        };

        let master = BackupDecryptionKey::new()
            .megolm_v1_public_key()
            .to_base64();
        let keys = json!({
            "device_keys": {},
            "master_keys": {(user_id.as_str()): {
                "user_id": user_id,
                "usage": ["master"],
                "keys": {(format!("ed25519:{master}")): master},
            }},
        });
        let deletions = Arc::new(AtomicUsize::new(0));
        let deleted = Arc::clone(&deletions);
        let homeserver = app(Arc::clone(&backups))
            .route("/_matrix/client/versions", versions())
            .route(
                "/_matrix/client/v3/keys/query",
                post(move || async move { Json(keys) }),
            )
            .route(
                "/_matrix/client/v3/keys/device_signing/upload",
                post(|| async {
                    let challenge = json!({
                        "session": "fixture",
                        "flows": [{"stages": ["m.login.password"]}]
                    });
                    (StatusCode::UNAUTHORIZED, Json(challenge))
                }),
            )
            // The backup routes only answer reads, so a deletion lands here.
            .method_not_allowed_fallback(move || async move {
                deleted.fetch_add(1, Ordering::Relaxed);
                StatusCode::METHOD_NOT_ALLOWED
            });
        let (account_id, server) = connect(&lifecycle, &user_id, homeserver, key).await;

        let stale = lifecycle.backup_coverage(account_id).await.unwrap();
        assert_eq!(stale.outcome(), BackupCoverageOutcome::KeysAtRisk);
        assert!(stale.can_import());

        // One inspection at a time: a second is refused, not queued.
        let permit = lifecycle.backup_reads.acquire().await.unwrap();
        assert!(matches!(
            lifecycle.backup_coverage(account_id).await,
            Err(Error::AccountBusy)
        ));
        drop(permit);

        let import = lifecycle.import_backup(account_id).await.unwrap();
        assert_eq!((import.imported, import.failed), (1, 0));
        assert_eq!(import.coverage.outcome(), BackupCoverageOutcome::Covered);
        assert_eq!(import.coverage.revision, stale.revision);

        let session_id = Uuid::new_v4();
        let submit =
            |command| lifecycle.change_encryption_recovery(account_id, session_id, command);
        let prepare = |revision: &str| {
            submit(Command::PrepareReset {
                backup_revision: Some(revision.to_owned()),
            })
        };
        let refused = |result| matches!(result, Err(Error::BackupChanged));

        // A homeserver that does not answer is not a change.
        let break_version = |broken| backups.lock().unwrap().broken = broken;
        break_version(vec![1]);
        assert!(matches!(
            prepare(&stale.revision).await,
            Err(Error::BackupCheckFailed)
        ));
        break_version(vec![]);

        bump();
        assert!(refused(prepare(&stale.revision).await));

        let revision = || async {
            lifecycle
                .backup_coverage(account_id)
                .await
                .unwrap()
                .revision
        };
        let Outcome::ConfirmReset { flow_id } = prepare(&revision().await).await.unwrap() else {
            panic!("expected a confirmation");
        };
        bump();
        assert!(refused(submit(Command::ConfirmReset(flow_id)).await));

        let Outcome::ConfirmReset { flow_id } = prepare(&revision().await).await.unwrap() else {
            panic!("expected a confirmation");
        };
        let Outcome::Password { flow_id } = submit(Command::ConfirmReset(flow_id)).await.unwrap()
        else {
            panic!("expected a password challenge");
        };
        bump();
        let authenticate = Command::Authenticate {
            flow_id,
            password: Some("fixture".to_owned()),
        };
        assert!(refused(submit(authenticate).await));
        assert_eq!(deletions.load(Ordering::Relaxed), 0);

        lifecycle.delete(account_id).await.unwrap();
        server.abort();
    }
}
