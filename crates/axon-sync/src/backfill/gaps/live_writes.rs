//! Journal missing live events before Sliding Sync advances its position.
//! SQLite is independent of the Postgres outage that can cause the failure.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axon_store::Store;
use matrix_sdk::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{GapSignal, PENDING_RETRY, PENDING_RETRY_MAX};

pub(super) const JOURNAL_KEY: &[u8] = b"axon.live_timeline_gaps.v1";

#[derive(Serialize, Deserialize)]
struct Batch {
    id: Uuid,
    rooms: BTreeMap<String, BTreeSet<String>>,
}

pub(super) struct LiveWrites {
    account_id: Uuid,
    store: Store,
    signal: Arc<GapSignal>,
    /// One room-sync response, grouped by room. Its callback runs under the
    /// SDK's position lock, after dispatch and before the position changes.
    staged: Mutex<Option<Batch>>,
    /// Whether the journal may contain work. This lock serializes the
    /// checkpoint and the worker's read, promote, and delete.
    journal_dirty: Mutex<bool>,
}

impl LiveWrites {
    pub(super) fn new(account_id: Uuid, store: Store, signal: Arc<GapSignal>) -> Self {
        Self {
            account_id,
            store,
            signal,
            staged: Mutex::new(None),
            // Start dirty to discover work left by a previous account run.
            journal_dirty: Mutex::new(true),
        }
    }

    pub(super) async fn stage(&self, room_id: &str, event_id: &str) {
        // The upsert can fail before Postgres validates its inputs. Ruma's
        // event ID parser accepts NUL, which Postgres rejects even in JSONB.
        if !super::storable_event_id(event_id) {
            tracing::error!(account_id = %self.account_id, %room_id, event_id = ?event_id,
                "event ID cannot be stored in Postgres; skipping live write repair");
            return;
        }
        self.staged
            .lock()
            .await
            .get_or_insert_with(|| Batch {
                id: Uuid::new_v4(),
                rooms: BTreeMap::new(),
            })
            .rooms
            .entry(room_id.to_owned())
            .or_default()
            .insert(event_id.to_owned());
    }

    pub(super) async fn checkpoint(
        &self,
        client: &Client,
        cancel: &CancellationToken,
    ) -> matrix_sdk::Result<()> {
        let mut staged = self.staged.lock().await;
        let Some(batch) = staged.as_ref() else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(batch)?;
        let mut delay = PENDING_RETRY;
        // Retain the SDK's position lock through a refusal. Returning an
        // error here would let offline mode immediately replay the whole
        // response as long as the homeserver's versions endpoint answers.
        loop {
            if cancel.is_cancelled() {
                return Err(matrix_sdk::Error::UnknownError(Box::new(
                    std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "live timeline repair checkpoint canceled",
                    ),
                )));
            }
            let result = async {
                let mut journal_dirty = self.journal_dirty.lock().await;
                // Keep one response in SQLite. Leave it intact until
                // Postgres accepts its repair.
                self.promote(client, &mut journal_dirty).await?;
                *journal_dirty = true;
                client
                    .state_store()
                    .set_custom_value(JOURNAL_KEY, bytes.clone())
                    .await?;
                Ok::<_, matrix_sdk::Error>(())
            }
            .await;
            let Err(err) = result else { break };
            tracing::warn!(account_id = %self.account_id, error = %err,
                retry_in_secs = delay.as_secs(), "live timeline repair checkpoint waiting for storage");
            // Release the journal lock during the wait so the worker can
            // make progress independently.
            tokio::select! {
                _ = cancel.cancelled() => {},
                _ = tokio::time::sleep(delay) => {},
            }
            delay = delay.saturating_mul(2).min(PENDING_RETRY_MAX);
        }
        tracing::info!(account_id = %self.account_id, repair_batch_id = %batch.id,
            rooms = batch.rooms.len(), "journaled missing live timeline events");
        *staged = None;
        Ok(())
    }

    pub(super) async fn flush(&self, client: &Client) -> matrix_sdk::Result<()> {
        let mut journal_dirty = self.journal_dirty.lock().await;
        self.promote(client, &mut journal_dirty)
            .await
            .inspect_err(|err| {
                tracing::warn!(account_id = %self.account_id, error = %err,
                    "live timeline gap journal could not be promoted; retrying");
            })
    }

    /// Caller owns the journal lock. A crash after the insert but before the
    /// removal can repeat the promotion using the same batch ID.
    async fn promote(&self, client: &Client, journal_dirty: &mut bool) -> matrix_sdk::Result<()> {
        if !*journal_dirty {
            return Ok(());
        }
        let state = client.state_store();
        if let Some(bytes) = state.get_custom_value(JOURNAL_KEY).await? {
            let batch: Batch = serde_json::from_slice(&bytes)?;
            self.store
                .record_live_write_gaps(self.account_id, batch.id, &batch.rooms)
                .await
                .map_err(|err| {
                    matrix_sdk::Error::UnknownError(Box::new(std::io::Error::other(
                        err.diagnostic_reason(),
                    )))
                })?;
            self.signal.mark();
            state.remove_custom_value(JOURNAL_KEY).await?;
        }
        *journal_dirty = false;
        Ok(())
    }
}
