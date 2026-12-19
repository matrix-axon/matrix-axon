//! Settling an account's asynchronous media sends at logout (ADR 0143
//! section 2; issue 1464).
//!
//! An attempt whose event request may have reached the homeserver settles
//! `outcome_unknown`, and only the device that sent it can learn otherwise:
//! the homeserver returns `unsigned.transaction_id` to that device alone.
//! Logout ends that device, so [`AccountLifecycle::logout`] settles the
//! account's sends in this order, after the account has left `active` (from
//! then on admission accepts nothing and the store writes no dispatch
//! marker, so no new event request starts):
//!
//! 1. [`stop_media_sends`](AccountLifecycle::stop_media_sends): the worker
//!    blocks the account's auth resends, fails its queued attempts and
//!    cancels its running ones, so every attempt is settled at the dispatch
//!    boundary.
//! 2. [`drain_media_send_evidence`](AccountLifecycle::drain_media_send_evidence):
//!    the account's sync, still running, has up to
//!    [`EVIDENCE_DRAIN`] to bring back the events of its ambiguous attempts.
//! 3. The sync task is reaped.
//! 4. [`settle_media_sends`](AccountLifecycle::settle_media_sends): with sync
//!    stopped, the store settles what is left and closes reconciliation for
//!    good on the rest.
//!
//! Then the session is invalidated. Boot finishes the store's part for any
//! logout a restart interrupted.

use std::time::Duration;

use axon_core::media_attempt::RETRY_RETENTION;
use axon_core::LiveFrame;
use axon_store::MediaSendRecord;
use uuid::Uuid;

use super::{AccountLifecycle, LifecycleError};

/// How long logout lets the account's sync record evidence for its ambiguous
/// sends before stopping it (ADR 0143 section 2).
#[cfg(not(test))]
pub(super) const EVIDENCE_DRAIN: Duration = Duration::from_secs(5);
// Test builds shrink the drain so the tests that run it out stay quick.
#[cfg(test)]
pub(super) const EVIDENCE_DRAIN: Duration = Duration::from_secs(1);

/// How often the drain looks at the store.
const DRAIN_POLL: Duration = Duration::from_millis(200);

impl AccountLifecycle {
    /// Step 1: stop the account's running and queued sends, if the worker is
    /// wired in. Never fails: step 4 settles in the store whatever is left.
    pub(super) async fn stop_media_sends(&self, account_id: Uuid) {
        if let Some(sends) = &self.media_sends {
            sends.stop_account(account_id).await;
        }
    }

    /// Step 2: while the account's sync task is still running, wait up to
    /// [`EVIDENCE_DRAIN`] for every send whose outcome is unknown to be
    /// settled by its event. Ingest records what it sees; each poll also
    /// sweeps events stored without that record. Returns at once if no sync
    /// is running or nothing is unresolved.
    pub(super) async fn drain_media_send_evidence(&self, account_id: Uuid) {
        let syncing = self
            .tasks
            .lock()
            .expect("task registry poisoned")
            .contains_key(&account_id);
        if !syncing {
            return;
        }
        let started = tokio::time::Instant::now();
        let deadline = started + EVIDENCE_DRAIN;
        loop {
            match self
                .store
                .reconcile_media_sends_from_events(Some(account_id))
                .await
            {
                Ok(reconciled) => {
                    for record in &reconciled {
                        self.publish_media_send(record);
                    }
                }
                Err(error) => {
                    tracing::warn!(%account_id, error = %error, "logout: looking for the events of open media sends failed");
                }
            }
            // A failed count is not a reason to stop early: the close after
            // the reap is final, so the drain keeps its full time.
            let unresolved = match self.store.count_unresolved_media_sends(account_id).await {
                Ok(unresolved) => Some(unresolved),
                Err(error) => {
                    tracing::warn!(%account_id, error = %error, "logout: counting unresolved media sends failed; still waiting for their events");
                    None
                }
            };
            if unresolved == Some(0) {
                if started.elapsed() >= DRAIN_POLL {
                    tracing::info!(%account_id, elapsed_ms = started.elapsed().as_millis(), "logout: every media send with an unknown outcome was resolved");
                }
                return;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                tracing::info!(%account_id, ?unresolved, drain_secs = EVIDENCE_DRAIN.as_secs(), "logout: media sends still unresolved after the drain; closing their reconciliation");
                return;
            }
            tokio::time::sleep(DRAIN_POLL.min(deadline - now)).await;
        }
    }

    /// Step 4, after the sync task has stopped: settle in the store what is
    /// left of the account's sends and close their reconciliation, publishing
    /// each change. A failure fails the logout, which a retry or boot
    /// finishes.
    pub(super) async fn settle_media_sends(&self, account_id: Uuid) -> Result<(), LifecycleError> {
        let logout = self
            .store
            .settle_media_sends_at_logout(account_id, RETRY_RETENTION)
            .await?;
        for settled in &logout.failed {
            self.publish_media_send(&settled.record);
        }
        for settled in &logout.interrupted {
            let record = &settled.record;
            // Its worker did not settle it within the stop's bound. The
            // upload rows it consumed are gone, but not their files: the
            // staging expiry sweep or the next boot removes those, and until
            // then they count against the staging budget.
            tracing::warn!(%account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, state = record.state.as_str(), consumed = settled.consumed.len(), "logout: a media send was still sending after its marker");
            self.publish_media_send(record);
        }
        for record in &logout.reconciled {
            tracing::info!(%account_id, room_id = %record.room_id, send_id = %record.send_id, event_id = record.event_id.as_deref(), "logout: media send reconciled from its stored event");
            self.publish_media_send(record);
        }
        for record in &logout.closed {
            tracing::info!(%account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, state = record.state.as_str(), "logout: media send reconciliation closed");
            self.publish_media_send(record);
        }
        Ok(())
    }

    fn publish_media_send(&self, record: &MediaSendRecord) {
        if let Some(status) = record.status() {
            // No subscriber is not an error: clients read the status back.
            let _ = self.live_tx.send(LiveFrame::MediaSendUpdated(status));
        }
    }
}
