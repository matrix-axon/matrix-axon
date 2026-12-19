//! ADR 0147. Test-only until clients can display the mismatch warning.

use std::collections::BTreeSet;

use axon_store::StoreError;
use matrix_sdk::ruma::OwnedUserId;

use super::{
    follow_changes, redecrypt_rows, retry_senders, AccountClient, RedecryptContext, SenderUpdates,
    ACCOUNT_RETRY_MAX_DELAY, RETRY_DELAY,
};

const USERS_PER_QUERY: usize = 128;

/// Subscribe before reconciling and drain the SDK broadcast even while the
/// initial selection update waits for a lock or backs off. If the stream ends,
/// the next subscription will reconcile again.
pub(super) async fn follow(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    changes: SenderUpdates,
) {
    let mut updates = Box::pin(follow_changes(changes, |senders| async move {
        tokio::join!(
            Box::pin(retry_senders(client, ctx, &senders)),
            queue_changes(ctx, &senders),
        );
    }));
    tokio::select! {
        () = &mut updates => {},
        () = schedule(ctx, None) => updates.await,
    }
}

/// The claimed sender may be a ghost. Match the changed users against the
/// receiving account's selections independently of the ordinary sender scan.
async fn queue_changes(ctx: &RedecryptContext<'_>, senders: &BTreeSet<OwnedUserId>) {
    let mut users = senders.iter().map(|user| user.as_str());
    loop {
        let chunk: Vec<_> = users.by_ref().take(USERS_PER_QUERY).collect();
        if chunk.is_empty() {
            return;
        }
        schedule(ctx, Some(&chunk)).await;
    }
}

async fn schedule(ctx: &RedecryptContext<'_>, users: Option<&[&str]>) {
    let account_id = ctx.account_id;
    let mut delay = RETRY_DELAY;
    while let Err(error) = ctx.store.queue_bridge_retries(account_id, users).await {
        tracing::warn!(%account_id, reason = error.diagnostic_reason(), "could not schedule bridge retries, will retry");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(ACCOUNT_RETRY_MAX_DELAY);
    }
}

/// Run alongside the SDK subscriptions so selecting a bot can wake pending
/// messages even when there are no further device or identity updates.
pub(super) async fn run(client: &AccountClient, ctx: &RedecryptContext<'_>) {
    let store = ctx.store.with_bulk_writes();
    let ctx = RedecryptContext {
        store: &store,
        ..*ctx
    };
    let mut delay = RETRY_DELAY;
    loop {
        match retry_page(client, &ctx).await {
            Ok(more) => {
                delay = RETRY_DELAY;
                if more {
                    continue;
                }
            }
            Err(error) => {
                tracing::warn!(account_id = %ctx.account_id, reason = error.diagnostic_reason(), "bridge retry paused at checkpoint");
            }
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(ACCOUNT_RETRY_MAX_DELAY);
    }
}

async fn retry_page(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
) -> Result<bool, StoreError> {
    let account_id = ctx.account_id;
    let Some((page, rows)) = ctx.store.next_bridge_retry(account_id).await? else {
        return Ok(false);
    };
    let selected = rows.len();
    let summary = Box::pin(redecrypt_rows(client, ctx, rows, None, None)).await;
    tracing::debug!(%account_id, room_id = page.room_id, selected,
        stored_attempts = summary.attempted_row_ids.len(), decrypted = summary.decrypted,
        still_refused = summary.still_refused, "bridge retry page finished");
    ctx.store
        .checkpoint_bridge_retry(page, &summary.attempted_row_ids)
        .await?;
    Ok(true)
}
