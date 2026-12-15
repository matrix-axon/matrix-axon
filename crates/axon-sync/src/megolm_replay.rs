//! ADR 0147. The callback runs during SDK sync, including while the SDK holds
//! its state-store lock. Never call back into the client or wait on a room
//! lock here. Use the existing, deadline-limited write pool.

use std::cell::Cell;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axon_store::megolm_replay::{Binding, Claim};
use axon_store::Store;
use futures_util::future::BoxFuture;
use matrix_sdk_base::crypto::{MegolmReplayCheck, MegolmReplayGuard};
use uuid::Uuid;

// The SDK exposes one UTD category for all replay refusals. Preserve the
// transient outcome for the explicit decrypt future only. Tokio scopes the
// value to each poll, including across task migration and cancellation.
// The SDK checks the parent first. Child failures cannot veto its success.
tokio::task_local! {
    static RETRYABLE: Cell<Option<bool>>;
}

#[derive(Debug)]
pub(crate) struct ReplayUnavailable;

pub(crate) async fn track_failure<T>(
    decrypt: impl Future<Output = T>,
) -> Result<T, ReplayUnavailable> {
    RETRYABLE
        .scope(Cell::new(None), async {
            let output = decrypt.await;
            if RETRYABLE.with(Cell::get) == Some(true) {
                Err(ReplayUnavailable)
            } else {
                Ok(output)
            }
        })
        .await
}

pub(crate) fn message_bytes(ciphertext: &str) -> Option<Vec<u8>> {
    matrix_sdk_base::crypto::vodozemac::megolm::MegolmMessage::from_base64(ciphertext)
        .ok()
        .map(|message| message.to_bytes())
}

struct AccountGuard {
    account_id: Uuid,
    store: Store,
}

pub(crate) fn guard(account_id: Uuid, store: &Store) -> Arc<dyn MegolmReplayGuard> {
    Arc::new(AccountGuard {
        account_id,
        store: store.clone(),
    })
}

impl MegolmReplayGuard for AccountGuard {
    fn check<'a>(&'a self, check: MegolmReplayCheck<'a>) -> BoxFuture<'a, bool> {
        let account_id = self.account_id;
        let room_id = check.room_id;
        let event_id = check.event_id;
        let key = Binding {
            account: account_id,
            session_id: check.session_id,
            index: check.message_index,
            event_id: event_id.as_str(),
            room: room_id.as_str(),
            sender: check.sender.as_str(),
            timestamp: check.origin_server_ts.0.into(),
            message: &check.message.to_bytes(),
        }
        .prepare();
        Box::pin(async move {
            // A lost commit acknowledgment is safe to retry. Bound the total
            // wait, even if pool acquisition or an account lock is stalled.
            let reserve = || {
                self.store.claim_megolm(
                    &key,
                    check.user_id.as_str(),
                    check.device_id.as_str(),
                    message_bytes,
                )
            };
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                match reserve().await {
                    Err(err) if !err.is_value_rejection() => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        reserve().await
                    }
                    other => other,
                }
            })
            .await;
            let retryable = match &result {
                Err(_) => true,
                Ok(Err(err)) => !err.is_value_rejection(),
                Ok(Ok(_)) => false,
            };
            let _ = RETRYABLE.try_with(|flag| {
                if flag.get().is_none() {
                    flag.set(Some(retryable));
                }
            });
            let reason = match result {
                Ok(Ok(Claim::First | Claim::Repeat)) => return true,
                Ok(Ok(Claim::Conflict)) => "replay_conflict",
                Ok(Ok(Claim::Inactive)) => "inactive_recipient",
                Ok(Err(err)) => err.diagnostic_reason(),
                Err(_) => "replay_timeout",
            };
            tracing::warn!(%account_id, %room_id, %event_id, reason, "withholding Megolm plaintext");
            false
        })
    }
}

/// Isolated SDK tests without an account database may only exercise the
/// decryption path if they install their own guard.
#[cfg(test)]
pub(crate) fn deny_all() -> Arc<dyn MegolmReplayGuard> {
    struct Deny;
    impl MegolmReplayGuard for Deny {
        fn check<'a>(&'a self, _: MegolmReplayCheck<'a>) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
    }
    Arc::new(Deny)
}

/// Block the guard's recipient check until the operation reports its timeout.
#[cfg(test)]
pub(crate) async fn with_stalled_ledger<T>(
    store: &Store,
    account_id: Uuid,
    attempt: impl Future<Output = T>,
) -> T {
    let mut lock = store.pool().begin().await.unwrap();
    sqlx_core::query::query("SELECT 1 FROM accounts WHERE account_id=$1 FOR UPDATE")
        .bind(account_id)
        .execute(&mut *lock)
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), attempt)
        .await
        .expect("replay check must time out");
    lock.rollback().await.unwrap();
    result
}
