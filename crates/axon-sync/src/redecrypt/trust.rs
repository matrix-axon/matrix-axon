//! Drivers for retries after changes to sender trust or account policy (ADR 0136).

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::time::Duration;

use axon_store::{PendingUtd, StoreError};
use futures_util::{stream, stream::BoxStream, StreamExt};
use matrix_sdk::{ruma::OwnedUserId, Client};
use tokio_util::sync::CancellationToken;

use super::{redecrypt_rows, RedecryptContext, RedecryptSummary};
use crate::client::AccountClient;

#[cfg(test)]
mod bridge;

const DEBOUNCE: Duration = Duration::from_secs(1);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const ACCOUNT_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);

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
        client: &AccountClient,
        ctx: &RedecryptContext<'_>,
        cancel: &CancellationToken,
    ) {
        match self {
            Self::SenderUpdates(updates) => tokio::select! {
                biased;
                _ = cancel.cancelled() => {},
                () = watch_trust(client, ctx, updates) => {},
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

async fn watch_trust(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    updates: Option<SenderUpdates>,
) {
    let senders = watch_senders(client, ctx, updates);
    // Until admission is enabled there is no reason for production to poll
    // selections or repeat SDK refusals for a bridge's ghost senders.
    #[cfg(test)]
    if client.recovery_store().is_some() {
        tokio::join!(Box::pin(senders), Box::pin(bridge::run(client, ctx)));
        return;
    }
    senders.await;
}

async fn watch_senders(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    mut updates: Option<SenderUpdates>,
) {
    loop {
        if let Some(changes) = updates.take() {
            follow_subscription(client, ctx, changes).await;
            tracing::warn!(account_id = %ctx.account_id, "trust change streams ended");
        }
        tokio::time::sleep(RETRY_DELAY).await;
        updates = subscribe(client, ctx.account_id).await;
    }
}

async fn follow_subscription(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    changes: SenderUpdates,
) {
    #[cfg(test)]
    if client.recovery_store().is_some() {
        return bridge::follow(client, ctx, changes).await;
    }
    follow_changes(changes, |senders| async move {
        retry_senders(client, ctx, &senders).await;
    })
    .await;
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
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    senders: &BTreeSet<OwnedUserId>,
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
                Ok(batch) => {
                    let Some(last) = batch.last() else { break };
                    after_id = last.id;
                    counts
                        .retry_batch(client, ctx, batch, Some(sender.as_str()))
                        .await;
                }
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

async fn retry_account(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    cancel: &CancellationToken,
) {
    let account_id = ctx.account_id;
    let mut counts = RetryCounts::default();
    let mut started = false;
    let mut delay = RETRY_DELAY;
    loop {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            result = resume_account(client, ctx, &mut counts, &mut started) => result,
        };
        match result {
            Ok(AccountPass::Finished) => {
                if started {
                    counts.log_run(account_id, "policy_disabled", "finished");
                }
                return;
            }
            Ok(AccountPass::WaitingForEvents) => {
                tracing::debug!(%account_id, "account trust retry paused; some event attempts are still pending");
            }
            Err(error) => {
                tracing::warn!(%account_id, %error, "account trust retry paused; will resume from checkpoint");
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(delay) => {},
        }
        delay = (delay * 2).min(ACCOUNT_RETRY_MAX_DELAY);
    }
    if started {
        counts.log_run(account_id, "policy_disabled", "interrupted");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AccountPass {
    Finished,
    WaitingForEvents,
}

async fn resume_account(
    client: &AccountClient,
    ctx: &RedecryptContext<'_>,
    counts: &mut RetryCounts,
    started: &mut bool,
) -> Result<AccountPass, StoreError> {
    let RedecryptContext {
        store, account_id, ..
    } = *ctx;
    let Some(mut cursor) = store.trust_refused_retry_cursor(account_id).await? else {
        return Ok(AccountPass::Finished);
    };
    *started = true;
    let mut scan_after = cursor;
    let mut blocked = false;
    loop {
        let batch = store
            .trust_refused_batch(account_id, None, scan_after)
            .await?;
        let Some(last) = batch.last() else {
            break;
        };
        scan_after = last.id;
        let keys: Vec<_> = batch.iter().map(|row| row.id).collect();
        let summary = counts.retry_batch(client, ctx, batch, None).await;
        // Leave the durable cursor before the first row without a stored
        // attempt. Keep scanning in memory so a room that is still missing
        // cannot hold up independent rooms later in the backlog.
        if !blocked {
            let stored: HashSet<_> = summary.attempted_row_ids.into_iter().collect();
            let next = keys
                .into_iter()
                .take_while(|id| stored.contains(id))
                .last()
                .unwrap_or(cursor);
            blocked = next < scan_after;
            if next != cursor {
                if !store
                    .checkpoint_trust_refused_retry(account_id, cursor, Some(next))
                    .await?
                {
                    return Ok(AccountPass::Finished);
                }
                cursor = next;
            }
        }
    }
    if blocked {
        return Ok(AccountPass::WaitingForEvents);
    }
    store
        .checkpoint_trust_refused_retry(account_id, cursor, None)
        .await?;
    Ok(AccountPass::Finished)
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
        client: &AccountClient,
        ctx: &RedecryptContext<'_>,
        rows: Vec<PendingUtd>,
        sender: Option<&str>,
    ) -> RedecryptSummary {
        let selected = rows.len();
        // A trust refusal means the SDK had the session. Reuse the normal
        // queue's decryption, transactional back-fill and live notification.
        let summary = redecrypt_rows(client, ctx, rows, None, None).await;
        self.selected += selected;
        self.decrypted += summary.decrypted;
        self.still_refused += summary.still_refused;
        tracing::info!(account_id = %ctx.account_id, sender, selected, stored_attempts = summary.attempted_row_ids.len(), decrypted = summary.decrypted,
            still_refused = summary.still_refused, "trust-refused message retry batch finished");
        summary
    }

    fn log_run(&self, account_id: uuid::Uuid, trigger: &str, outcome: &str) {
        tracing::info!(%account_id, trigger, outcome, selected = self.selected, decrypted = self.decrypted,
            still_refused = self.still_refused, "trust-refused message retry run");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axon_core::{DatabaseConfig, DatabaseTimeouts, LiveFrame};
    use axon_store::Store;
    use axum::{extract::Path, routing::post, Json, Router};
    use matrix_sdk::cross_process_lock::CrossProcessLockConfig;
    use matrix_sdk::ruma::{room_id, user_id, RoomId};
    use matrix_sdk_base::crypto::store::{types::Changes, CryptoStore, MemoryStore};
    use matrix_sdk_base::crypto::vodozemac::megolm::{GroupSession, SessionConfig};
    use matrix_sdk_base::store::StoreConfig;
    use serde_json::json;
    use tokio::sync::{broadcast, mpsc, Notify};
    use uuid::Uuid;

    use super::*;
    use crate::redecrypt::backup_gate_tests::client_with_homeserver;
    use crate::redecrypt::key_arrival_tests::{encrypted_event, inbound_session};

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn trust_refused_retry_survives_cold_rooms_and_failed_writes() {
        let store = Store::connect_with_config(&DatabaseConfig {
            url: std::env::var("DATABASE_URL").unwrap(),
            max_connections: 3,
            timeouts: DatabaseTimeouts {
                lock_secs: 1,
                ..Default::default()
            },
        })
        .await
        .unwrap();
        let account_id = store
            .upsert_account(
                &format!("@trust-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .unwrap()
            .account_id;
        store
            .set_exclude_insecure_devices(account_id, true)
            .await
            .unwrap();
        store
            .set_exclude_insecure_devices(account_id, false)
            .await
            .unwrap();
        let bulk = store.with_bulk_writes();
        let (live_tx, mut live_rx) = broadcast::channel(256);
        let ctx = RedecryptContext {
            store: &bulk,
            account_id,
            index: None,
            live_tx: &live_tx,
        };

        let crypto_store = Arc::new(MemoryStore::new());
        let builder = Client::builder().store_config(
            StoreConfig::new(CrossProcessLockConfig::SingleProcess)
                .crypto_store(Arc::clone(&crypto_store)),
        );
        let app = Router::new().route(
            "/_matrix/client/v3/rooms/{room_id}/join",
            post(|Path(room_id): Path<String>| async move { Json(json!({"room_id": room_id})) }),
        );
        let client = AccountClient::sdk_only(client_with_homeserver(builder, app).await);
        let ready = room_id!("!ready:localhost");
        let cold = room_id!("!cold:localhost");
        let mut ready_outbound = GroupSession::new(SessionConfig::version_1());
        let mut cold_outbound = GroupSession::new(SessionConfig::version_1());
        let ready_key = inbound_session(ready, &ready_outbound);
        let cold_key = inbound_session(cold, &cold_outbound);
        let ready_sender_key = ready_key.sender_key().to_base64();
        let cold_sender_key = cold_key.sender_key().to_base64();
        crypto_store
            .save_changes(Changes {
                inbound_group_sessions: vec![ready_key, cold_key],
                ..Default::default()
            })
            .await
            .unwrap();

        let prefix = insert_refused(
            &store,
            account_id,
            ready,
            "$prefix",
            &mut ready_outbound,
            &ready_sender_key,
        )
        .await;
        insert_refused(
            &store,
            account_id,
            ready,
            "$locked",
            &mut ready_outbound,
            &ready_sender_key,
        )
        .await;
        // The envelope of `$locked` refers to a poll, so decrypting it changes that
        // poll, whatever it turns out to be (ADR 0155 section 6).
        for sql in [
            "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, content) \
             VALUES ($1, '$poll', $2, '@unknown:localhost', 1, 'm.poll.start', '{}', '{}')",
            "UPDATE events SET raw_event = jsonb_set(raw_event, '{content,m.relates_to}', \
                 '{\"rel_type\": \"m.reference\", \"event_id\": \"$poll\"}') \
             WHERE account_id = $1 AND room_id = $2 AND event_id = '$locked'",
        ] {
            sqlx_core::query::query(sql)
                .bind(account_id)
                .bind(ready.as_str())
                .execute(store.pool())
                .await
                .unwrap();
        }
        // Fill the first batch with rows awaiting hydration. The next page
        // contains a ready room, and must be processed before that gap clears.
        for i in 0..126 {
            insert_refused(
                &store,
                account_id,
                cold,
                &format!("$cold-{i}"),
                &mut cold_outbound,
                &cold_sender_key,
            )
            .await;
        }
        // All of them refer to one poll, which is announced once for the batch.
        for sql in [
            "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, content) \
             VALUES ($1, '$cold-poll', $2, '@unknown:localhost', 1, 'm.poll.start', '{}', '{}')",
            "UPDATE events SET raw_event = jsonb_set(raw_event, '{content,m.relates_to}', \
                 '{\"rel_type\": \"m.reference\", \"event_id\": \"$cold-poll\"}') \
             WHERE account_id = $1 AND room_id = $2 AND content IS NULL",
        ] {
            sqlx_core::query::query(sql)
                .bind(account_id)
                .bind(cold.as_str())
                .execute(store.pool())
                .await
                .unwrap();
        }
        insert_refused(
            &store,
            account_id,
            ready,
            "$later-page",
            &mut ready_outbound,
            &ready_sender_key,
        )
        .await;

        let mut counts = RetryCounts::default();
        let mut started = false;
        assert_eq!(
            resume_account(&client, &ctx, &mut counts, &mut started)
                .await
                .unwrap(),
            AccountPass::WaitingForEvents
        );
        assert_eq!(
            store.trust_refused_retry_cursor(account_id).await.unwrap(),
            Some(0)
        );

        client.join_room_by_id(ready).await.unwrap();
        let mut lock = store.pool().begin().await.unwrap();
        sqlx_core::query::query(
            "SELECT id FROM events WHERE account_id = $1 AND event_id = '$locked' FOR UPDATE",
        )
        .bind(account_id)
        .execute(&mut *lock)
        .await
        .unwrap();
        assert_eq!(
            resume_account(&client, &ctx, &mut counts, &mut started)
                .await
                .unwrap(),
            AccountPass::WaitingForEvents
        );
        assert_eq!(
            store.trust_refused_retry_cursor(account_id).await.unwrap(),
            Some(prefix)
        );
        assert!(store
            .get_event(account_id, "$locked")
            .await
            .unwrap()
            .unwrap()
            .content
            .is_none());
        assert!(store
            .get_event(account_id, "$cold-0")
            .await
            .unwrap()
            .unwrap()
            .content
            .is_none());
        assert!(store
            .get_event(account_id, "$later-page")
            .await
            .unwrap()
            .unwrap()
            .content
            .is_some());
        lock.rollback().await.unwrap();

        client.join_room_by_id(cold).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(20),
            retry_account(&client, &ctx, &CancellationToken::new()),
        )
        .await
        .unwrap();
        assert_eq!(
            store.trust_refused_retry_cursor(account_id).await.unwrap(),
            None
        );
        assert!(store
            .trust_refused_batch(account_id, None, 0)
            .await
            .unwrap()
            .is_empty());
        let mut decrypted = BTreeSet::new();
        let mut polls = Vec::new();
        while let Ok(frame) = live_rx.try_recv() {
            match frame {
                LiveFrame::EventDecrypted(frame) => assert!(decrypted.insert(frame.event_id)),
                LiveFrame::PollChanged(frame) => {
                    let votes = match frame.event_id.as_str() {
                        "$poll" => usize::from(decrypted.contains("$locked")),
                        _ => decrypted
                            .iter()
                            .filter(|id| id.starts_with("$cold-"))
                            .count(),
                    };
                    polls.push((frame.event_id, votes));
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        polls.sort();
        assert_eq!(
            polls,
            [("$cold-poll".to_owned(), 126), ("$poll".to_owned(), 1)],
            "each poll once, after the frames of its decrypted events"
        );
        assert_eq!(decrypted.len(), 129);
        assert!(decrypted.contains("$locked"));
        assert!(decrypted.contains("$cold-0"));
    }

    async fn insert_refused(
        store: &Store,
        account_id: Uuid,
        room: &RoomId,
        event_id: &str,
        outbound: &mut GroupSession,
        sender_key: &str,
    ) -> i64 {
        let raw = encrypted_event(room, event_id, outbound, sender_key);
        sqlx_core::query_scalar::query_scalar(
            "INSERT INTO events (account_id, event_id, room_id, sender, origin_ts, event_type, raw_event, utd_reason) \
             VALUES ($1, $2, $3, '@unknown:localhost', 1, 'm.room.encrypted', $4, 'sender_not_trusted') RETURNING id",
        )
        .bind(account_id).bind(event_id).bind(room.as_str()).bind(raw)
        .fetch_one(store.pool()).await.unwrap()
    }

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
