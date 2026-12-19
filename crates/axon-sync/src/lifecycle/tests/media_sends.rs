//! Logout settles the account's asynchronous media sends (ADR 0143 section
//! 2; issue 1464): it stops them, waits a bounded time for sync to bring
//! back the events of ambiguous ones, and closes reconciliation on the rest.

use super::*;
use std::pin::Pin;

use axon_core::media_attempt::{MediaSendStatus, RETRY_RETENTION};
use axon_store::{
    MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest, MediaSendEvidence,
    MediaSendIdentity, MediaSendMarker, MediaSendReconciliation, MediaSendSettlement,
    MediaSendState, MediaUploadKind, NewMediaUpload,
};

use crate::engine::AccountTask;
use crate::lifecycle::media_sends::EVIDENCE_DRAIN;

const HS: &str = "https://hs.example.org";
const ROOM: &str = "!room:localhost";

/// The worker as logout sees it: records each stop, and whether the
/// account's sync task was still registered then.
#[derive(Default)]
struct Worker {
    stops: Mutex<Vec<(Uuid, bool)>>,
    tasks: Mutex<Option<TaskRegistry>>,
}

impl MediaSendsAtLogout for Worker {
    fn stop_account(
        &self,
        account_id: Uuid,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let syncing = self
            .tasks
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tasks| tasks.lock().unwrap().contains_key(&account_id));
        self.stops.lock().unwrap().push((account_id, syncing));
        Box::pin(async {})
    }
}

/// A lifecycle with `worker` wired in.
async fn lifecycle_with_worker(worker: &Arc<Worker>) -> AccountLifecycle {
    let lc = lifecycle().await;
    *worker.tasks.lock().unwrap() = Some(lc.tasks.clone());
    lc.with_media_sends(worker.clone())
}

/// A stand-in sync task that runs until cancelled.
fn syncing(lc: &AccountLifecycle, account_id: Uuid) {
    let cancel = CancellationToken::new();
    let task = AccountTask::spawn(&lc.tracker, cancel.clone(), async move {
        cancel.cancelled().await;
    });
    lc.tasks.lock().unwrap().insert(account_id, task);
}

/// An attempt that reached its dispatch marker and settled
/// `outcome_unknown`, reconciliation open. Returns `(send_id, attempt)`.
async fn unknown_send(store: &Store, account_id: Uuid, user: &str) -> (Uuid, i32) {
    // Signed in on the device the attempt is accepted under.
    store
        .set_account_matrix_session(account_id, "DEVICE", "token", "test-key")
        .await
        .unwrap();
    let upload_id = Uuid::new_v4();
    store
        .insert_media_upload(&NewMediaUpload {
            upload_id,
            account_id,
            kind: MediaUploadKind::File,
            filename: "report.pdf",
            content_type: Some("application/pdf"),
            size_bytes: 3,
            path: "/staging/report",
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        })
        .await
        .unwrap();
    let identity = MediaSendIdentity {
        matrix_user_id: user.into(),
        homeserver_url: HS.into(),
        device_id: "DEVICE".into(),
    };
    let txn_id = format!("t-{}", Uuid::new_v4().simple());
    let MediaSendAdmission::Reserved {
        send_id, attempt, ..
    } = store
        .begin_media_send_admission(&MediaSendAdmissionRequest {
            account_id,
            room_id: ROOM,
            txn_id: &txn_id,
            identity: &identity,
            fingerprint: &[7; 32],
            retry_of: None,
            upload_ids: &[upload_id],
        })
        .await
        .unwrap()
    else {
        panic!("reserved");
    };
    store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &identity,
            request: &serde_json::json!({ "upload_id": upload_id }),
            thumbnail: None,
            queue_window: Duration::from_secs(900),
        })
        .await
        .unwrap()
        .expect("accepted");
    store
        .start_media_send(send_id, attempt)
        .await
        .unwrap()
        .unwrap();
    store
        .media_send_uploaded(send_id, attempt)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
        MediaSendMarker::Written
    );
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETRY_RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(settled.record.reconciliation_open);
    (send_id, attempt)
}

async fn send(store: &Store, account_id: Uuid, send_id: Uuid) -> axon_store::MediaSendRecord {
    store
        .get_media_send(account_id, ROOM, send_id)
        .await
        .unwrap()
        .expect("send")
}

fn statuses(rx: &mut broadcast::Receiver<LiveFrame>) -> Vec<MediaSendStatus> {
    let mut statuses = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let LiveFrame::MediaSendUpdated(status) = frame {
            statuses.push(status);
        }
    }
    statuses
}

/// Evidence that arrives during the drain settles the send `sent`, and
/// logout stops waiting as soon as nothing is unresolved. The worker is
/// stopped first, while sync still runs.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_settles_a_send_whose_event_arrives_during_the_drain() {
    let worker = Arc::new(Worker::default());
    let lc = lifecycle_with_worker(&worker).await;
    let user = format!("@logout-media-{}:localhost", Uuid::new_v4());
    let acct = lc.store.upsert_account(&user, HS).await.unwrap();
    let (send_id, attempt) = unknown_send(&lc.store, acct.account_id, &user).await;
    syncing(&lc, acct.account_id);

    // Ingest brings the event back while logout drains.
    let ingest = tokio::spawn({
        let store = lc.store.clone();
        let (account_id, user) = (acct.account_id, user.clone());
        async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            store
                .reconcile_media_send(&MediaSendEvidence {
                    account_id,
                    room_id: ROOM,
                    sender: &user,
                    send_id,
                    attempt,
                    event_id: "$arrived",
                })
                .await
                .unwrap()
        }
    });
    let started = tokio::time::Instant::now();
    lc.logout(acct.account_id).await.expect("logout succeeds");
    let elapsed = started.elapsed();

    assert!(matches!(
        ingest.await.unwrap(),
        MediaSendReconciliation::Reconciled(_)
    ));
    let row = send(&lc.store, acct.account_id, send_id).await;
    assert_eq!(row.state, MediaSendState::Sent);
    assert_eq!(row.event_id.as_deref(), Some("$arrived"));
    assert!(
        elapsed < EVIDENCE_DRAIN,
        "logout waited {elapsed:?} after the last send resolved"
    );
    assert_eq!(
        *worker.stops.lock().unwrap(),
        [(acct.account_id, true)],
        "the worker stops the sends before sync stops"
    );

    delete_account(&lc.store, acct.account_id).await;
}

/// A send the drain does not resolve has its reconciliation closed for
/// good once sync stops, a change clients are told of. Later evidence
/// changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_closes_reconciliation_the_drain_did_not_resolve() {
    let worker = Arc::new(Worker::default());
    let lc = lifecycle_with_worker(&worker).await;
    let mut rx = lc.live_tx.subscribe();
    let user = format!("@logout-media-{}:localhost", Uuid::new_v4());
    let acct = lc.store.upsert_account(&user, HS).await.unwrap();
    let (send_id, attempt) = unknown_send(&lc.store, acct.account_id, &user).await;
    let before = send(&lc.store, acct.account_id, send_id).await;
    syncing(&lc, acct.account_id);

    let started = tokio::time::Instant::now();
    lc.logout(acct.account_id).await.expect("logout succeeds");
    assert!(started.elapsed() >= EVIDENCE_DRAIN, "logout drains first");

    let row = send(&lc.store, acct.account_id, send_id).await;
    assert_eq!(row.state, MediaSendState::OutcomeUnknown);
    assert!(!row.reconciliation_open);
    assert_eq!(row.revision, before.revision + 1);
    let published = statuses(&mut rx);
    assert!(
        published
            .iter()
            .any(|s| s.send_id == send_id && !s.reconciliation_open && s.revision == row.revision),
        "{published:?}"
    );

    let late = lc
        .store
        .reconcile_media_send(&MediaSendEvidence {
            account_id: acct.account_id,
            room_id: ROOM,
            sender: &user,
            send_id,
            attempt,
            event_id: "$late",
        })
        .await
        .unwrap();
    assert!(matches!(late, MediaSendReconciliation::Unchanged(Some(_))));

    delete_account(&lc.store, acct.account_id).await;
}

/// With no sync running there is nothing to wait for: logout closes at
/// once. Delete stops the worker's sends too.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_without_sync_closes_at_once_and_delete_stops_sends() {
    let worker = Arc::new(Worker::default());
    let lc = lifecycle_with_worker(&worker).await;
    let user = format!("@logout-media-{}:localhost", Uuid::new_v4());
    let acct = lc.store.upsert_account(&user, HS).await.unwrap();
    let (send_id, _) = unknown_send(&lc.store, acct.account_id, &user).await;

    let started = tokio::time::Instant::now();
    lc.logout(acct.account_id).await.expect("logout succeeds");
    assert!(started.elapsed() < EVIDENCE_DRAIN);
    assert!(
        !send(&lc.store, acct.account_id, send_id)
            .await
            .reconciliation_open
    );

    lc.delete(acct.account_id).await.expect("delete succeeds");
    assert_eq!(
        *worker.stops.lock().unwrap(),
        [(acct.account_id, false), (acct.account_id, false)]
    );
}

/// Review finding (#1552): a close that fails still takes the cached
/// client and invalidates the session, since the close needs only the
/// store. The logout fails, and a retry finishes the close.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_close_still_ends_the_session_and_a_retry_finishes_it() {
    let worker = Arc::new(Worker::default());
    let lc = lifecycle_with_worker(&worker).await;
    let user = format!("@logout-media-{}:localhost", Uuid::new_v4());
    let acct = lc.store.upsert_account(&user, HS).await.unwrap();
    let (send_id, _) = unknown_send(&lc.store, acct.account_id, &user).await;
    // `server_versions` skips the discovery request, so this builds offline.
    let client = matrix_sdk::Client::builder()
        .homeserver_url("http://127.0.0.1:9")
        .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
        .build()
        .await
        .expect("offline client");
    lc.manager.inject_for_test(acct.account_id, client).await;

    // The close's update of this account's sends fails.
    let trigger = format!("logout_close_{}", Uuid::new_v4().simple());
    let exec = |sql: String| {
        let pool = lc.store.pool().clone();
        async move {
            sqlx_core::query::query(&sql).execute(&pool).await.unwrap();
        }
    };
    exec(format!(
        "CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'injected failure'; END $$"
    ))
    .await;
    exec(format!(
        "CREATE TRIGGER {trigger} BEFORE UPDATE ON media_sends FOR EACH ROW \
         WHEN (NEW.account_id = '{}') EXECUTE FUNCTION {trigger}()",
        acct.account_id
    ))
    .await;
    let failed = lc.logout(acct.account_id).await;
    exec(format!("DROP TRIGGER {trigger} ON media_sends")).await;
    exec(format!("DROP FUNCTION {trigger}()")).await;

    assert!(failed.is_err(), "the close failed");
    assert!(
        lc.manager.take(acct.account_id).await.is_none(),
        "the session ended anyway"
    );
    assert!(
        send(&lc.store, acct.account_id, send_id)
            .await
            .reconciliation_open
    );

    lc.logout(acct.account_id).await.expect("a retry succeeds");
    assert!(
        !send(&lc.store, acct.account_id, send_id)
            .await
            .reconciliation_open
    );

    delete_account(&lc.store, acct.account_id).await;
}
