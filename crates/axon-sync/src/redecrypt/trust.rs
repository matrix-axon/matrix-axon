//! Drivers for retries after changes to sender trust or account policy (ADR 0136).

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

use axon_store::{StoreError, TrustRefusedBatch};
use futures_util::{stream, stream::BoxStream, StreamExt};
use matrix_sdk::{ruma::OwnedUserId, Client};
use tokio_util::sync::CancellationToken;

use super::{redecrypt_rows, RedecryptContext};

const DEBOUNCE: Duration = Duration::from_secs(1);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(5);

type SenderUpdates = BoxStream<'static, Vec<OwnedUserId>>;

pub(crate) enum RetryMode {
    SenderUpdates(Option<SenderUpdates>),
    Account,
}

impl RetryMode {
    /// Subscribe before starting sync so the first response's trust changes
    /// are available to the worker too.
    pub(crate) async fn prepare(client: &Client, strict: bool, account_id: uuid::Uuid) -> Self {
        if strict {
            Self::SenderUpdates(subscribe(client, account_id).await)
        } else {
            Self::Account
        }
    }

    pub(super) async fn run(
        self,
        client: &Client,
        ctx: &RedecryptContext<'_>,
        cancel: &CancellationToken,
    ) {
        match self {
            Self::SenderUpdates(updates) => tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                () = watch_senders(client, ctx, updates) => {},
            },
            Self::Account => {
                // Use the same back-fill and provenance writes as the rest of
                // the queue, on the bulk connection for this account-wide job.
                let store = ctx.store.with_bulk_writes();
                let ctx = RedecryptContext {
                    store: &store,
                    ..*ctx
                };
                retry_account(client, &ctx, cancel).await;
            }
        }
    }
}

async fn subscribe(client: &Client, account_id: uuid::Uuid) -> Option<SenderUpdates> {
    let encryption = client.encryption();
    let streams = tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
        tokio::try_join!(
            encryption.devices_stream(),
            encryption.user_identities_stream()
        )
    })
    .await;
    match streams {
        Ok(Ok((devices, identities))) => {
            let devices = devices.map(|updates| {
                updates
                    .new
                    .into_keys()
                    .chain(updates.changed.into_keys())
                    .collect()
            });
            let identities = identities.map(|updates| {
                updates
                    .new
                    .into_keys()
                    .chain(updates.changed.into_keys())
                    .collect()
            });
            Some(stream::select(devices, identities).boxed())
        }
        Ok(Err(error)) => {
            tracing::warn!(%account_id, %error, "failed to subscribe to trust changes");
            None
        }
        Err(_) => {
            tracing::warn!(%account_id, "timed out subscribing to trust changes");
            None
        }
    }
}

async fn watch_senders(
    client: &Client,
    ctx: &RedecryptContext<'_>,
    mut updates: Option<SenderUpdates>,
) {
    loop {
        if let Some(changes) = updates.take() {
            follow_changes(changes, |senders| retry_senders(client, ctx, senders)).await;
            tracing::warn!(account_id = %ctx.account_id, "trust change streams ended");
        }
        tokio::time::sleep(RETRY_DELAY).await;
        updates = subscribe(client, ctx.account_id).await;
    }
}

/// A fixed window starting at the first update coalesces both streams. Keep
/// polling the SDK while a window's rows are retried since its broadcast can
/// drop updates if the subscriber falls behind.
async fn follow_changes<F, Fut>(mut updates: SenderUpdates, mut retry: F)
where
    F: FnMut(BTreeSet<OwnedUserId>) -> Fut,
    Fut: Future<Output = ()>,
{
    let mut pending = BTreeSet::new();
    loop {
        while pending.is_empty() {
            let Some(senders) = updates.next().await else {
                return;
            };
            pending.extend(senders);
        }

        let window = tokio::time::sleep(DEBOUNCE);
        tokio::pin!(window);
        loop {
            tokio::select! {
                biased;
                _ = &mut window => break,
                senders = updates.next() => match senders {
                    Some(senders) => pending.extend(senders),
                    None => {
                        retry(pending).await;
                        return;
                    }
                },
            }
        }

        let work = retry(std::mem::take(&mut pending));
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                () = &mut work => break,
                senders = updates.next() => match senders {
                    Some(senders) => pending.extend(senders),
                    None => {
                        work.await;
                        if !pending.is_empty() {
                            retry(pending).await;
                        }
                        return;
                    }
                },
            }
        }
    }
}

async fn retry_senders(
    client: &Client,
    ctx: &RedecryptContext<'_>,
    senders: BTreeSet<OwnedUserId>,
) {
    let account_id = ctx.account_id;
    let mut counts = RetryCounts::default();
    for sender in senders {
        let mut after_id = 0;
        loop {
            match ctx
                .store
                .trust_refused_batch(account_id, Some(sender.as_str()), after_id)
                .await
            {
                Ok(Some(batch)) => {
                    after_id = batch.last_id;
                    counts
                        .retry_batch(client, ctx, batch, Some(sender.as_str()))
                        .await;
                }
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%account_id, %sender, %error, "failed to load trust-refused messages for sender");
                    break;
                }
            }
        }
    }
    if counts.selected > 0 {
        counts.log_run(account_id, "sender_changes", "finished");
    }
}

async fn retry_account(client: &Client, ctx: &RedecryptContext<'_>, cancel: &CancellationToken) {
    let account_id = ctx.account_id;
    let mut counts = RetryCounts::default();
    let mut started = false;
    loop {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = resume_account(client, ctx, &mut counts, &mut started) => result,
        };
        match result {
            Ok(()) => {
                if started {
                    counts.log_run(account_id, "policy_disabled", "finished");
                }
                return;
            }
            Err(error) => {
                tracing::warn!(%account_id, %error, "account trust retry paused; will resume from checkpoint");
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(RETRY_DELAY) => {},
                }
            }
        }
    }
    if started {
        counts.log_run(account_id, "policy_disabled", "interrupted");
    }
}

async fn resume_account(
    client: &Client,
    ctx: &RedecryptContext<'_>,
    counts: &mut RetryCounts,
    started: &mut bool,
) -> Result<(), StoreError> {
    let RedecryptContext {
        store, account_id, ..
    } = *ctx;
    let Some(mut cursor) = store.trust_refused_retry_cursor(account_id).await? else {
        return Ok(());
    };
    *started = true;
    loop {
        let next = match store.trust_refused_batch(account_id, None, cursor).await? {
            Some(batch) => {
                let last_id = batch.last_id;
                // A crash or shutdown mid-batch leaves the cursor alone. The
                // next run selects only rows that are still refused.
                counts.retry_batch(client, ctx, batch, None).await;
                Some(last_id)
            }
            None => None,
        };
        if !store
            .checkpoint_trust_refused_retry(account_id, cursor, next)
            .await?
        {
            return Ok(());
        }
        let Some(next) = next else {
            return Ok(());
        };
        cursor = next;
    }
}

#[derive(Default)]
struct RetryCounts {
    selected: usize,
    decrypted: usize,
    still_refused: usize,
}

impl RetryCounts {
    async fn retry_batch(
        &mut self,
        client: &Client,
        ctx: &RedecryptContext<'_>,
        batch: TrustRefusedBatch,
        sender: Option<&str>,
    ) {
        let selected = batch.rows.len();
        // A trust refusal means the SDK had the session. Reuse the normal
        // queue's decryption, transactional back-fill and live notification.
        let summary = redecrypt_rows(client, ctx, batch.rows, None, None).await;
        self.selected += selected;
        self.decrypted += summary.decrypted;
        self.still_refused += summary.still_refused;
        tracing::info!(account_id = %ctx.account_id, sender, selected, decrypted = summary.decrypted,
            still_refused = summary.still_refused, "trust-refused message retry batch finished");
    }

    fn log_run(&self, account_id: uuid::Uuid, trigger: &str, outcome: &str) {
        tracing::info!(%account_id, trigger, outcome, selected = self.selected, decrypted = self.decrypted,
            still_refused = self.still_refused, "trust-refused message retry run");
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::user_id;
    use tokio::sync::{mpsc, Notify};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn deduplicates_bursts_and_keeps_reading_while_a_retry_runs() {
        let alice = user_id!("@alice:example.org").to_owned();
        let bob = user_id!("@bob:example.org").to_owned();
        let (changes_tx, mut changes_rx) = mpsc::unbounded_channel();
        let changes = stream::poll_fn(move |cx| changes_rx.poll_recv(cx)).boxed();
        let (batches_tx, mut batches_rx) = mpsc::unbounded_channel();
        let resume = Notify::new();

        let driver = follow_changes(changes, |batch| {
            batches_tx.send(batch).unwrap();
            resume.notified()
        });
        let input = async {
            changes_tx.send(vec![alice.clone()]).unwrap();
            changes_tx.send(vec![alice.clone(), bob.clone()]).unwrap();
            assert_eq!(
                batches_rx.recv().await.unwrap(),
                BTreeSet::from([alice.clone(), bob])
            );

            changes_tx.send(vec![alice.clone()]).unwrap();
            changes_tx.send(vec![alice.clone()]).unwrap();
            tokio::time::sleep(DEBOUNCE).await;
            assert!(batches_rx.try_recv().is_err());
            resume.notify_one();

            assert_eq!(batches_rx.recv().await.unwrap(), BTreeSet::from([alice]));
            resume.notify_one();
            drop(changes_tx);
        };
        tokio::join!(driver, input);
    }
}
