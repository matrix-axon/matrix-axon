//! Signing an account out when its homeserver ends the session (ADR 0154,
//! issue 766).
//!
//! matrix-sdk reports a session the homeserver no longer accepts on its
//! session-change broadcast, and then keeps syncing. Left alone it never
//! stops: a refused OAuth refresh reads as a lost connection, which offline
//! mode answers by trying again at once, several times a second. So:
//!
//! 1. `run_account` ends the run at the first [`SessionChange::UnknownToken`],
//!    which stops the requests whatever the later steps decide.
//! 2. Once its workers have stopped, it asks again with [`confirm`]. A sign-out
//!    costs the user a new device, so one refusal is not enough.
//! 3. The supervisor [`report`](SessionRejections::report)s a confirmed
//!    rejection, and [`AccountLifecycle::sign_out_rejected_sessions`] signs the
//!    account out. That is a separate task because signing out waits for the
//!    supervised task to finish.
//!
//! The report is not queued durably and may be lost. The supervisor keeps its
//! ordinary backoff until it is cancelled, so an account whose sign-out failed
//! (a database outage, say) is found and reported again on the next attempt,
//! and one whose sign-out a restart interrupted is found again after boot.

use std::time::Duration;

use matrix_sdk::{Client, SessionChange};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::lifecycle::AccountLifecycle;

/// How long [`confirm`] waits before it asks the homeserver again, so a refusal
/// from a homeserver that is restarting, or from a worker that has not yet seen
/// a new token, has time to clear.
#[cfg(not(test))]
const CONFIRM_DELAY: Duration = Duration::from_secs(5);
#[cfg(test)]
const CONFIRM_DELAY: Duration = Duration::from_millis(50);

/// Bound on the confirming request, including the SDK's own retries and a token
/// refresh. Timing out is safe for the refresh: the SDK detaches it, so a
/// rotated token still reaches the session writer.
#[cfg(not(test))]
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(test)]
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);

/// Reports waiting for the sign-out task. A report that does not fit is
/// repeated by the supervisor.
const REPORT_CAPACITY: usize = 32;

/// Wait until the SDK reports that the homeserver refused the session.
/// Cancel-safe. Never returns if the client is gone.
pub(crate) async fn refused(changes: &mut broadcast::Receiver<SessionChange>) {
    loop {
        match changes.recv().await {
            Ok(SessionChange::UnknownToken(_)) => return,
            Ok(SessionChange::TokensRefreshed) | Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    }
}

/// Whether the newest change already received is a refusal. A token refresh
/// after a refusal means the session works again.
pub(crate) fn already_refused(changes: &mut broadcast::Receiver<SessionChange>) -> bool {
    let mut refused = false;
    loop {
        match changes.try_recv() {
            Ok(SessionChange::UnknownToken(_)) => refused = true,
            Ok(SessionChange::TokensRefreshed) => refused = false,
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                return refused
            }
        }
    }
}

/// Ask the homeserver once more whether it refuses this session. `true` only if
/// it answers and refuses again. A homeserver that accepts the session, fails,
/// or does not answer leaves the account signed in, for the supervisor to
/// retry.
///
/// Call this after the run's sync and workers have stopped, but while the
/// account's OAuth session writer still runs: the request may refresh the
/// token, and a rotated token that is not stored would end the session for
/// real.
pub(crate) async fn confirm(client: &Client, account_id: Uuid, cancel: &CancellationToken) -> bool {
    let probe = async {
        tokio::time::sleep(CONFIRM_DELAY).await;
        let mut changes = client.subscribe_to_session_changes();
        let answer = tokio::time::timeout(CONFIRM_TIMEOUT, client.whoami()).await;
        match answer {
            // The SDK alone knows whether a failed refresh was refused or just
            // did not get through, and it says so on the broadcast.
            Ok(Err(error)) if already_refused(&mut changes) => {
                tracing::warn!(%account_id, %error, "homeserver refused the session again; it has ended");
                true
            }
            Ok(Err(error)) => {
                tracing::warn!(%account_id, %error, "could not confirm that the homeserver ended the session; keeping the account signed in");
                false
            }
            Ok(Ok(_)) => {
                tracing::info!(%account_id, "homeserver accepts the session after refusing it once; keeping the account signed in");
                false
            }
            Err(_) => {
                tracing::warn!(%account_id, timeout_secs = CONFIRM_TIMEOUT.as_secs(), "homeserver did not answer whether the session has ended; keeping the account signed in");
                false
            }
        }
    };
    cancel.run_until_cancelled(probe).await.unwrap_or(false)
}

/// A confirmed rejection of the session that one supervised task was using.
#[derive(Debug, Clone)]
pub(crate) struct SessionRejection {
    pub(crate) account_id: Uuid,
    /// The supervised task's own cancellation token. Every lifecycle verb that
    /// replaces or ends the session cancels it first, under the identity lock,
    /// so a cancelled token means this report is about a session that is
    /// already gone.
    pub(crate) run: CancellationToken,
}

/// Carries confirmed rejections from the supervised tasks to the sign-out task.
#[derive(Debug, Clone)]
pub(crate) struct SessionRejections(broadcast::Sender<SessionRejection>);

impl Default for SessionRejections {
    fn default() -> Self {
        Self(broadcast::channel(REPORT_CAPACITY).0)
    }
}

impl SessionRejections {
    pub(crate) fn report(&self, rejection: SessionRejection) {
        // Lost only when nothing listens (the engine is starting or stopping).
        // The supervisor reports again after its backoff.
        let _ = self.0.send(rejection);
    }

    fn subscribe(&self) -> broadcast::Receiver<SessionRejection> {
        self.0.subscribe()
    }
}

impl AccountLifecycle {
    /// Sign out every account whose homeserver ended its session, until the
    /// engine shuts down. Each sign-out gets its own task, so one that waits
    /// for a busy account does not delay another.
    ///
    /// Subscribes before it returns the future, so nothing reported after this
    /// call is missed.
    pub(crate) fn sign_out_rejected_sessions(
        self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut rejections = self.session_rejections().subscribe();
        async move {
            let cancel = self.engine_cancel().clone();
            loop {
                let rejection = tokio::select! {
                    () = cancel.cancelled() => return,
                    rejection = rejections.recv() => match rejection {
                        Ok(rejection) => rejection,
                        Err(broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::warn!(missed, "missed ended-session reports; the supervisor will repeat them");
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                };
                let lifecycle = self.clone();
                let cancel = cancel.clone();
                self.task_tracker().spawn(async move {
                    let account_id = rejection.account_id;
                    // Stopping part-way is the same as a crash there: the row
                    // is either still `active`, and found again after boot, or
                    // `deactivated`, and boot settles what is left.
                    let signed_out = cancel
                        .run_until_cancelled(lifecycle.sign_out_rejected(rejection))
                        .await;
                    if let Some(Err(error)) = signed_out {
                        tracing::error!(%account_id, %error, "could not finish signing out an account whose session ended");
                    }
                });
            }
        }
    }
}
