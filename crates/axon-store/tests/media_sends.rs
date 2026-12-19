//! Integration tests for asynchronous media-send records (ADR 0143 section 2,
//! issues 1463 and 1464).
//!
//! Like the other store tests these need a running Postgres and are `#[ignore]`d
//! by default. Recovery and expiry act on every account, so run them one at a
//! time:
//!
//! ```sh
//! DATABASE_URL=postgres://axon:axon@127.0.0.1:5432/axon cargo test -p axon-store --test media_sends -- --ignored --test-threads=1
//! ```

mod common;

use std::time::Duration;

use axon_core::media_attempt::matrix_transaction_id;
use axon_store::{
    AccountState, MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest,
    MediaSendConflict, MediaSendEvidence, MediaSendIdentity, MediaSendMarker,
    MediaSendReconciliation, MediaSendSettlement, MediaSendState, MediaSendThumbnail,
    MediaUploadKind, MediaUploadState, NewEvent, NewMediaUpload, Store,
};
use chrono::Utc;
use common::test_account;
use sqlx_core::row::Row;
use uuid::Uuid;

const ROOM: &str = "!room:localhost";
const SENDER: &str = "@sender:localhost";
const QUEUE: Duration = Duration::from_secs(15 * 60);
const RETENTION: Duration = Duration::from_secs(15 * 60);

fn identity(device: &str) -> MediaSendIdentity {
    MediaSendIdentity {
        matrix_user_id: SENDER.into(),
        homeserver_url: "https://hs.example.org".into(),
        device_id: device.into(),
    }
}

/// An active account signed in on `DEVICE`, the device [`Txn`] admits under.
async fn signed_in(store: &Store, prefix: &str) -> Uuid {
    let account_id = test_account(store, prefix).await;
    sign_in(store, account_id, "DEVICE").await;
    account_id
}

/// Store a new session on `device`, as a login does.
async fn sign_in(store: &Store, account_id: Uuid, device: &str) {
    store
        .set_account_matrix_session(account_id, device, "token", "key")
        .await
        .expect("session");
}

async fn staged(store: &Store, account_id: Uuid) -> Uuid {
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
            expires_at: Utc::now() + chrono::Duration::hours(24),
        })
        .await
        .expect("stage");
    upload_id
}

struct Txn {
    account_id: Uuid,
    txn_id: String,
    fingerprint: [u8; 32],
    identity: MediaSendIdentity,
}

impl Txn {
    fn new(account_id: Uuid) -> Self {
        Self {
            account_id,
            txn_id: format!("t-{}", Uuid::new_v4().simple()),
            fingerprint: [7; 32],
            identity: identity("DEVICE"),
        }
    }

    fn request<'a>(
        &'a self,
        retry_of: Option<i32>,
        upload_ids: &'a [Uuid],
    ) -> MediaSendAdmissionRequest<'a> {
        MediaSendAdmissionRequest {
            account_id: self.account_id,
            room_id: ROOM,
            txn_id: &self.txn_id,
            identity: &self.identity,
            fingerprint: &self.fingerprint,
            retry_of,
            upload_ids,
        }
    }

    async fn begin(
        &self,
        store: &Store,
        retry_of: Option<i32>,
        ids: &[Uuid],
    ) -> MediaSendAdmission {
        store
            .begin_media_send_admission(&self.request(retry_of, ids))
            .await
            .expect("begin")
    }

    /// Reserve and accept, returning `(send_id, attempt)`.
    async fn admit(&self, store: &Store, retry_of: Option<i32>, ids: &[Uuid]) -> (Uuid, i32) {
        let MediaSendAdmission::Reserved {
            send_id, attempt, ..
        } = self.begin(store, retry_of, ids).await
        else {
            panic!("reserved");
        };
        let request = serde_json::json!({ "upload_id": ids[0] });
        let accepted = store
            .accept_media_send(&MediaSendAcceptance {
                send_id,
                attempt,
                identity: &self.identity,
                request: &request,
                thumbnail: None,
                queue_window: QUEUE,
            })
            .await
            .expect("accept")
            .expect("provisional");
        assert_eq!(accepted.state, MediaSendState::Queued);
        assert_eq!(accepted.attempt, attempt);
        (send_id, attempt)
    }
}

async fn upload_row(
    pool: &sqlx_postgres::PgPool,
    upload_id: Uuid,
) -> Option<(String, Option<Uuid>)> {
    sqlx_core::query::query("SELECT state, send_id FROM media_uploads WHERE upload_id = $1")
        .bind(upload_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|row| (row.get("state"), row.get("send_id")))
}

/// The initial request reserves its transaction and claims its uploads in one
/// step; a replay while it is admitted joins it; acceptance makes it visible
/// and every later request without `retry_of` is a lookup.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_initial_request_is_reserved_accepted_and_then_replayed() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let (original, thumb) = (
        staged(&store, account_id).await,
        staged(&store, account_id).await,
    );
    let txn = Txn::new(account_id);

    let MediaSendAdmission::Reserved {
        send_id,
        attempt,
        uploads,
    } = txn.begin(&store, None, &[original, thumb]).await
    else {
        panic!("reserved");
    };
    assert_eq!(attempt, 1);
    assert_eq!(
        uploads.iter().map(|u| u.upload_id).collect::<Vec<_>>(),
        [original, thumb],
        "in the order the request named them"
    );
    assert!(uploads.iter().all(|u| u.state == MediaUploadState::Sending));
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("sending".into(), Some(send_id)))
    );

    // Not visible, and a replay joins the running admission.
    assert!(store
        .get_media_send(account_id, ROOM, send_id)
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        txn.begin(&store, None, &[Uuid::new_v4()]).await,
        MediaSendAdmission::InProgress { send_id: id } if id == send_id
    ));
    assert!(matches!(
        txn.begin(&store, Some(1), &[]).await,
        MediaSendAdmission::Conflict(MediaSendConflict::NoAcceptedAttempt)
    ));

    let thumbnail = MediaSendThumbnail {
        bytes: vec![1, 2, 3],
        mimetype: "image/jpeg".into(),
        width: 4,
        height: 3,
    };
    let request = serde_json::json!({ "caption": "hi" });
    let accepted = store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &txn.identity,
            request: &request,
            thumbnail: Some(&thumbnail),
            queue_window: QUEUE,
        })
        .await
        .unwrap()
        .expect("accepted");
    assert_eq!(accepted.state, MediaSendState::Queued);
    assert_eq!(accepted.revision, 1);
    assert_eq!(accepted.accepted_selectors, [0]);
    assert!(accepted.provisional.is_none());
    assert!(accepted.queue_deadline.is_some_and(|d| d > Utc::now()));
    assert!(
        store
            .accept_media_send(&MediaSendAcceptance {
                send_id,
                attempt,
                identity: &txn.identity,
                request: &request,
                thumbnail: None,
                queue_window: QUEUE,
            })
            .await
            .unwrap()
            .is_none(),
        "accepted once"
    );

    // A lost 202: the same POST, with replacement uploads, is a lookup that
    // claims nothing.
    let replacement = staged(&store, account_id).await;
    let MediaSendAdmission::Existing(existing) = txn.begin(&store, None, &[replacement]).await
    else {
        panic!("a lookup");
    };
    assert_eq!(existing.send_id, send_id);
    assert_eq!(
        upload_row(&pool, replacement).await,
        Some(("staged".into(), None))
    );
    // A different message under the same transaction.
    let other = Txn {
        fingerprint: [8; 32],
        ..txn
    };
    assert!(matches!(
        other.begin(&store, None, &[replacement]).await,
        MediaSendAdmission::Conflict(MediaSendConflict::Fingerprint)
    ));

    // The worker gets the request and thumbnail it was accepted with.
    let job = store
        .start_media_send(send_id, 1)
        .await
        .unwrap()
        .expect("started");
    assert_eq!(job.record.state, MediaSendState::Uploading);
    assert_eq!(job.request, request);
    assert_eq!(job.thumbnail, Some(thumbnail));
    assert_eq!(job.uploads.len(), 2);
    assert!(
        store.start_media_send(send_id, 1).await.unwrap().is_none(),
        "claimed once"
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Claiming is all or nothing, and abandoning releases every claim: the
/// initial request's row goes, so the next POST can reserve it again.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn claims_are_all_or_nothing_and_abandoning_releases_them() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let original = staged(&store, account_id).await;
    let missing = Uuid::new_v4();
    let txn = Txn::new(account_id);

    assert!(matches!(
        txn.begin(&store, None, &[original, missing]).await,
        MediaSendAdmission::UploadUnavailable(id) if id == missing
    ));
    assert!(matches!(
        txn.begin(&store, None, &[original, original]).await,
        MediaSendAdmission::DuplicateUpload(id) if id == original
    ));
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("staged".into(), None))
    );
    let rows: (i64,) =
        sqlx_core::query_as::query_as("SELECT count(*) FROM media_sends WHERE txn_id = $1")
            .bind(&txn.txn_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows.0, 0, "a repeated id reserves nothing");
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("staged".into(), None))
    );

    let MediaSendAdmission::Reserved {
        send_id, attempt, ..
    } = txn.begin(&store, None, &[original]).await
    else {
        panic!("reserved once the missing upload is dropped");
    };
    assert!(store
        .abandon_media_send_admission(send_id, attempt)
        .await
        .unwrap());
    assert!(!store
        .abandon_media_send_admission(send_id, attempt)
        .await
        .unwrap());
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("staged".into(), None))
    );
    assert!(matches!(
        txn.begin(&store, None, &[original]).await,
        MediaSendAdmission::Reserved { send_id: id, .. } if id != send_id
    ));

    common::cleanup_account(&pool, account_id).await;
}

/// Two concurrent first requests: exactly one reserves, the other joins it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn concurrent_duplicates_reserve_once() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let (a, b) = (
        staged(&store, account_id).await,
        staged(&store, account_id).await,
    );
    let txn = Txn::new(account_id);

    let (a, b) = ([a], [b]);
    let (first, second) = tokio::join!(txn.begin(&store, None, &a), txn.begin(&store, None, &b));
    let reserved = [&first, &second]
        .iter()
        .filter(|r| matches!(r, MediaSendAdmission::Reserved { .. }))
        .count();
    let joined = [&first, &second]
        .iter()
        .filter(|r| matches!(r, MediaSendAdmission::InProgress { .. }))
        .count();
    assert_eq!((reserved, joined), (1, 1), "{first:?} {second:?}");

    common::cleanup_account(&pool, account_id).await;
}

/// A duplicate whose insert loses to another admission, which is abandoned
/// before the duplicate's lock is granted, finds the transaction free again
/// and reserves it. It must not answer the conflict a `retry_of` with
/// nothing to retry gets, which the caller cannot tell apart from this.
///
/// The interleaving, made deterministic: a raw transaction inserts the row
/// and holds it uncommitted, so the duplicate's first lock finds nothing and
/// its insert waits on that commit and then conflicts. A statement trigger,
/// which fires for an insert that did nothing, deletes the row inside the
/// duplicate's transaction: the abandon landing between the conflict and the
/// lock.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_duplicate_that_outlives_an_abandoned_admission_reserves() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let upload = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let first = Uuid::new_v4();

    let fixture = [
        format!(
            "CREATE OR REPLACE FUNCTION media_sends_test_abandon() RETURNS trigger \
             LANGUAGE plpgsql AS $$ BEGIN \
               IF current_setting('axon.test_winner', true) IS DISTINCT FROM 'on' THEN \
                 DELETE FROM media_sends WHERE send_id = '{first}'; \
               END IF; \
               RETURN NULL; \
             END $$"
        ),
        "CREATE TRIGGER media_sends_test_abandon AFTER INSERT ON media_sends \
         FOR EACH STATEMENT EXECUTE FUNCTION media_sends_test_abandon()"
            .to_owned(),
    ];
    for statement in &fixture {
        sqlx_core::query::query(statement)
            .execute(&pool)
            .await
            .unwrap();
    }

    let mut winner = pool.begin().await.unwrap();
    // The trigger must not fire on the winner's own insert.
    sqlx_core::query::query("SET LOCAL axon.test_winner = 'on'")
        .execute(&mut *winner)
        .await
        .unwrap();
    sqlx_core::query::query(
        "INSERT INTO media_sends \
           (send_id, account_id, room_id, txn_id, matrix_user_id, homeserver_url, \
            device_id, fingerprint, state, provisional_attempt, provisional_selector) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'admitting', 1, 0)",
    )
    .bind(first)
    .bind(account_id)
    .bind(ROOM)
    .bind(&txn.txn_id)
    .bind(&txn.identity.matrix_user_id)
    .bind(&txn.identity.homeserver_url)
    .bind(&txn.identity.device_id)
    .bind(&txn.fingerprint[..])
    .execute(&mut *winner)
    .await
    .unwrap();
    let ids = [upload];
    let (duplicate, ()) = tokio::join!(txn.begin(&store, None, &ids), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        winner.commit().await.unwrap();
    });

    for statement in [
        "DROP TRIGGER media_sends_test_abandon ON media_sends",
        "DROP FUNCTION media_sends_test_abandon()",
    ] {
        sqlx_core::query::query(statement)
            .execute(&pool)
            .await
            .unwrap();
    }
    let MediaSendAdmission::Reserved {
        send_id, uploads, ..
    } = duplicate
    else {
        panic!("the duplicate reserves the freed transaction: {duplicate:?}");
    };
    assert_ne!(send_id, first);
    assert_eq!(uploads[0].upload_id, upload);

    common::cleanup_account(&pool, account_id).await;
}

/// The worker's path to `sent`: the marker is written once and only while
/// `sending`, and settling consumes the uploads in the same transaction.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_sent_attempt_consumes_its_uploads() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let original = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let (send_id, attempt) = txn.admit(&store, None, &[original]).await;
    // Neither outcome that says the event was transmitted can settle an
    // attempt before its marker: queued, uploading, or sending unmarked.
    let unsettled = |stage: &'static str| {
        let store = &store;
        async move {
            for settlement in [
                MediaSendSettlement::Sent { event_id: "$early" },
                MediaSendSettlement::OutcomeUnknown,
            ] {
                assert!(
                    store
                        .settle_media_send(send_id, attempt, settlement, RETENTION)
                        .await
                        .unwrap()
                        .is_none(),
                    "{stage}"
                );
            }
        }
    };
    unsettled("queued").await;

    assert_eq!(
        store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
        MediaSendMarker::NotSending,
        "not sending yet"
    );
    store
        .start_media_send(send_id, attempt)
        .await
        .unwrap()
        .expect("started");
    unsettled("uploading").await;
    let sending = store
        .media_send_uploaded(send_id, attempt)
        .await
        .unwrap()
        .expect("sending");
    assert_eq!(sending.state, MediaSendState::Sending);
    unsettled("sending without the marker").await;
    assert_eq!(
        upload_row(&pool, original).await.map(|row| row.0),
        Some("sending".into())
    );
    assert_eq!(
        store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
        MediaSendMarker::Written
    );
    assert_eq!(
        store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
        MediaSendMarker::NotSending,
        "once"
    );

    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Sent { event_id: "$e" },
            RETENTION,
        )
        .await
        .unwrap()
        .expect("settled");
    assert_eq!(settled.record.state, MediaSendState::Sent);
    assert_eq!(settled.record.event_id.as_deref(), Some("$e"));
    assert_eq!(
        settled.record.revision, 4,
        "accept, start, uploaded, settle"
    );
    assert_eq!(settled.consumed.len(), 1);
    assert!(upload_row(&pool, original).await.is_none());
    assert!(
        store
            .settle_media_send(
                send_id,
                attempt,
                MediaSendSettlement::OutcomeUnknown,
                RETENTION
            )
            .await
            .unwrap()
            .is_none(),
        "settled once"
    );
    let request: Option<serde_json::Value> =
        sqlx_core::query::query("SELECT request FROM media_sends WHERE send_id = $1")
            .bind(send_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("request");
    assert!(request.is_none(), "the request is not kept past settlement");

    // A retry of a sent send is a lookup.
    let another = staged(&store, account_id).await;
    assert!(matches!(
        txn.begin(&store, Some(1), &[another]).await,
        MediaSendAdmission::Existing(r) if r.state == MediaSendState::Sent
    ));

    common::cleanup_account(&pool, account_id).await;
}

/// A confirmed failure releases the uploads with a short expiry, and a retry
/// of that attempt is admitted as the next one, with replacement uploads.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_failed_attempt_can_be_retried_once_per_attempt() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let original = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let (send_id, attempt) = txn.admit(&store, None, &[original]).await;
    store
        .start_media_send(send_id, attempt)
        .await
        .unwrap()
        .expect("started");

    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Failed {
                error_code: "upload_failed",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .expect("settled");
    assert_eq!(settled.released.len(), 1);
    assert!(settled.released[0].expires_at <= Utc::now() + chrono::Duration::minutes(15));
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("staged".into(), None))
    );

    // A stale or unknown selector conflicts; the current one is admitted.
    let replacement = staged(&store, account_id).await;
    assert!(matches!(
        txn.begin(&store, Some(2), &[replacement]).await,
        MediaSendAdmission::Conflict(MediaSendConflict::StaleRetry)
    ));
    let MediaSendAdmission::Reserved {
        attempt: second, ..
    } = txn.begin(&store, Some(1), &[replacement]).await
    else {
        panic!("retry reserved");
    };
    assert_eq!(second, 2);
    // While it is admitted the send still reads as failed, and the same
    // retry joins it.
    let status = store
        .get_media_send(account_id, ROOM, send_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((status.state, status.attempt), (MediaSendState::Failed, 1));
    assert!(matches!(
        txn.begin(&store, Some(1), &[original]).await,
        MediaSendAdmission::InProgress { .. }
    ));

    // Abandoning keeps the failed attempt for another try.
    assert!(store
        .abandon_media_send_admission(send_id, second)
        .await
        .unwrap());
    assert_eq!(
        upload_row(&pool, replacement).await,
        Some(("staged".into(), None))
    );
    let (_, second) = txn.admit(&store, Some(1), &[replacement]).await;
    let status = store
        .get_media_send(account_id, ROOM, send_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.attempt, second);
    assert_eq!(status.accepted_selectors, [0, 1]);
    // Replaying the accepted retry is a lookup, even after it moved on.
    assert!(matches!(
        txn.begin(&store, Some(1), &[original]).await,
        MediaSendAdmission::Existing(r) if r.attempt == 2
    ));

    common::cleanup_account(&pool, account_id).await;
}

/// An unknown outcome consumes the uploads and can never take another
/// attempt, even when `retry_of` names its current attempt.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_unknown_outcome_takes_no_further_attempt() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let original = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let (send_id, attempt) = txn.admit(&store, None, &[original]).await;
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
    store
        .mark_media_send_dispatched(send_id, attempt)
        .await
        .unwrap();
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(settled.record.reconciliation_open);
    assert_eq!(settled.consumed.len(), 1);

    let again = staged(&store, account_id).await;
    assert!(matches!(
        txn.begin(&store, Some(1), &[again]).await,
        MediaSendAdmission::Existing(r) if r.state == MediaSendState::OutcomeUnknown
    ));
    assert_eq!(
        upload_row(&pool, again).await,
        Some(("staged".into(), None))
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Boot recovery: abandoned admissions are released (a provisional retry
/// keeps its failed attempt), work before the marker is queued again, work
/// after it is an unknown outcome, and the legacy reset leaves job claims be.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn boot_recovery_releases_requeues_and_settles_unknown() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;

    // An initial admission a restart abandoned.
    let abandoned_upload = staged(&store, account_id).await;
    let abandoned = Txn::new(account_id);
    let MediaSendAdmission::Reserved {
        send_id: abandoned_id,
        ..
    } = abandoned.begin(&store, None, &[abandoned_upload]).await
    else {
        panic!();
    };
    // A retry admission a restart abandoned.
    let retried_upload = staged(&store, account_id).await;
    let retried = Txn::new(account_id);
    let (retried_id, first) = retried.admit(&store, None, &[retried_upload]).await;
    store
        .start_media_send(retried_id, first)
        .await
        .unwrap()
        .unwrap();
    store
        .settle_media_send(
            retried_id,
            first,
            MediaSendSettlement::Failed {
                error_code: "x",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    let MediaSendAdmission::Reserved { .. } =
        retried.begin(&store, Some(1), &[retried_upload]).await
    else {
        panic!();
    };
    // Interrupted while uploading, and after the marker.
    let uploading_upload = staged(&store, account_id).await;
    let uploading = Txn::new(account_id);
    let (uploading_id, a) = uploading.admit(&store, None, &[uploading_upload]).await;
    store
        .start_media_send(uploading_id, a)
        .await
        .unwrap()
        .unwrap();
    let dispatched_upload = staged(&store, account_id).await;
    let dispatched = Txn::new(account_id);
    let (dispatched_id, b) = dispatched.admit(&store, None, &[dispatched_upload]).await;
    store
        .start_media_send(dispatched_id, b)
        .await
        .unwrap()
        .unwrap();
    store
        .media_send_uploaded(dispatched_id, b)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .mark_media_send_dispatched(dispatched_id, b)
            .await
            .unwrap(),
        MediaSendMarker::Written
    );

    // The legacy reset runs too and must not steal job claims.
    store.reconcile_sending_media_uploads().await.unwrap();
    assert_eq!(
        upload_row(&pool, uploading_upload).await,
        Some(("sending".into(), Some(uploading_id)))
    );

    let recovery = store.recover_media_sends(QUEUE, RETENTION).await.unwrap();
    assert!(recovery.abandoned >= 2);
    let exists: Option<(Uuid,)> =
        sqlx_core::query_as::query_as("SELECT send_id FROM media_sends WHERE send_id = $1")
            .bind(abandoned_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert!(
        exists.is_none(),
        "an initial request never accepted is gone"
    );
    assert_eq!(
        upload_row(&pool, abandoned_upload).await,
        Some(("staged".into(), None))
    );
    assert_eq!(
        upload_row(&pool, retried_upload).await,
        Some(("staged".into(), None))
    );
    let status = store
        .get_media_send(account_id, ROOM, retried_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (status.state, status.provisional),
        (MediaSendState::Failed, None)
    );

    let requeued = recovery
        .requeued
        .iter()
        .find(|r| r.send_id == uploading_id)
        .expect("requeued");
    assert_eq!(requeued.state, MediaSendState::Queued);
    assert_eq!(
        upload_row(&pool, uploading_upload).await,
        Some(("sending".into(), Some(uploading_id)))
    );
    let unknown = recovery
        .dispatched
        .iter()
        .find(|s| s.record.send_id == dispatched_id)
        .expect("unknown");
    assert_eq!(unknown.record.state, MediaSendState::OutcomeUnknown);
    assert!(upload_row(&pool, dispatched_upload).await.is_none());
    // The requeued attempt runs again from the start.
    assert!(store
        .start_media_send(uploading_id, a)
        .await
        .unwrap()
        .is_some());

    common::cleanup_account(&pool, account_id).await;
}

/// A queued attempt past its deadline fails as a retryable `queue_timeout`
/// and cannot then be started.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_queued_attempt_expires() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send").await;
    let original = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let MediaSendAdmission::Reserved {
        send_id, attempt, ..
    } = txn.begin(&store, None, &[original]).await
    else {
        panic!();
    };
    let request = serde_json::json!({});
    store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &txn.identity,
            request: &request,
            thumbnail: None,
            queue_window: Duration::ZERO,
        })
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .start_media_send(send_id, attempt)
            .await
            .unwrap()
            .is_none(),
        "past its deadline"
    );
    let expired = store.expire_queued_media_sends(RETENTION).await.unwrap();
    let settled = expired
        .iter()
        .find(|s| s.record.send_id == send_id)
        .expect("expired");
    assert_eq!(settled.record.state, MediaSendState::Failed);
    assert_eq!(
        settled.record.error_code.as_deref(),
        Some(axon_core::media_attempt::failure_codes::QUEUE_TIMEOUT)
    );
    assert!(settled.record.retry_allowed);
    assert_eq!(
        upload_row(&pool, original).await,
        Some(("staged".into(), None))
    );

    common::cleanup_account(&pool, account_id).await;
}

/// ADR 0143 section 5: when admission is full, a request that only looks a
/// send up is still answered, without a lock or a claim; one that would
/// reserve an attempt is `None`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_lookup_answers_without_reserving_or_claiming() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-send-lookup").await;
    let txn = Txn::new(account_id);
    let first = staged(&store, account_id).await;
    let lookup = |retry_of, ids: &'static [Uuid]| {
        let request = txn.request(retry_of, ids);
        let store = store.clone();
        async move { store.lookup_media_send_admission(&request).await.unwrap() }
    };
    // A new transaction would reserve; a retry of one is a conflict.
    assert!(lookup(None, &[]).await.is_none());
    assert!(matches!(
        lookup(Some(1), &[]).await,
        Some(MediaSendAdmission::Conflict(
            MediaSendConflict::NoAcceptedAttempt
        ))
    ));

    let (send_id, attempt) = txn.admit(&store, None, &[first]).await;
    let other = staged(&store, account_id).await;
    let request = txn.request(None, std::slice::from_ref(&other));
    let Some(MediaSendAdmission::Existing(record)) =
        store.lookup_media_send_admission(&request).await.unwrap()
    else {
        panic!("a replay is a lookup");
    };
    assert_eq!(record.send_id, send_id);
    assert_eq!(
        upload_row(&pool, other).await,
        Some(("staged".into(), None)),
        "nothing is claimed"
    );
    let mut conflicting = Txn::new(account_id);
    conflicting.txn_id.clone_from(&txn.txn_id);
    conflicting.fingerprint = [8; 32];
    assert!(matches!(
        store
            .lookup_media_send_admission(&conflicting.request(None, &[]))
            .await
            .unwrap(),
        Some(MediaSendAdmission::Conflict(MediaSendConflict::Fingerprint))
    ));

    // A retry the failed send can take would reserve.
    store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Failed {
                error_code: "upstream_error",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .expect("settled");
    assert!(store
        .lookup_media_send_admission(&txn.request(Some(1), &[]))
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        store
            .lookup_media_send_admission(&txn.request(Some(2), &[]))
            .await
            .unwrap(),
        Some(MediaSendAdmission::Conflict(MediaSendConflict::StaleRetry))
    ));
}

/// Admit an initial request and take it to its dispatch marker, as a worker
/// does just before the room-event request. Returns `(send_id, attempt)`.
async fn dispatched(store: &Store, txn: &Txn) -> (Uuid, i32) {
    let original = staged(store, txn.account_id).await;
    let (send_id, attempt) = txn.admit(store, None, &[original]).await;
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
    (send_id, attempt)
}

/// A dispatched attempt settled `outcome_unknown`, reconciliation open.
async fn unknown(store: &Store, txn: &Txn) -> (Uuid, i32) {
    let (send_id, attempt) = dispatched(store, txn).await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.record.state, MediaSendState::OutcomeUnknown);
    assert!(settled.record.reconciliation_open);
    (send_id, attempt)
}

/// A dispatched attempt the homeserver rejected, retryable, with no event
/// seen: `failed` with reconciliation open.
async fn rejected_after_marker(store: &Store, txn: &Txn) -> (Uuid, i32) {
    let (send_id, attempt) = dispatched(store, txn).await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Failed {
                error_code: "rate_limited",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.record.state, MediaSendState::Failed);
    assert!(settled.record.retry_allowed);
    assert!(settled.record.reconciliation_open);
    assert_eq!(settled.released.len(), 1);
    (send_id, attempt)
}

/// Store an event as sync ingest would: `raw_event` carries `unsigned`,
/// with `txn_id` as its transaction ID when given. Returns its event ID.
async fn stored_event(
    store: &Store,
    account_id: Uuid,
    room_id: &str,
    sender: &str,
    txn_id: Option<&str>,
    origin_ts: i64,
) -> String {
    let event_id = format!("$evt-{}:localhost", Uuid::new_v4().simple());
    let content = serde_json::json!({ "msgtype": "m.file", "body": "report.pdf" });
    let mut unsigned = serde_json::json!({ "age": 12 });
    if let Some(txn_id) = txn_id {
        unsigned["transaction_id"] = txn_id.into();
    }
    store
        .upsert_event(&NewEvent {
            event_id: &event_id,
            room_id,
            account_id,
            sender,
            origin_ts,
            event_type: "m.room.message",
            content: Some(content.clone()),
            raw_event: serde_json::json!({
                "type": "m.room.message",
                "event_id": event_id,
                "sender": sender,
                "origin_server_ts": origin_ts,
                "content": content,
                "unsigned": unsigned,
            }),
            megolm_session_id: None,
            redacts: None,
            relates_to: None,
            decrypted_body_text: None,
        })
        .await
        .expect("store event");
    event_id
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

async fn record(store: &Store, account_id: Uuid, send_id: Uuid) -> axon_store::MediaSendRecord {
    store
        .get_media_send(account_id, ROOM, send_id)
        .await
        .unwrap()
        .expect("send")
}

/// Settling a dispatched attempt looks for its stored event first (ADR 0143
/// section 2): the event wins over an unknown outcome and over a reported
/// rejection, and only an event that matches every part counts.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_stored_event_settles_a_dispatched_attempt_as_sent() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;

    // The worker's answer was lost, but sync stored the event first.
    let lost = Txn::new(account_id);
    let (send_id, attempt) = dispatched(&store, &lost).await;
    let event_id = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt)),
        now_ms(),
    )
    .await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.record.state, MediaSendState::Sent);
    assert_eq!(settled.record.event_id.as_deref(), Some(event_id.as_str()));
    assert!(!settled.record.reconciliation_open);
    assert_eq!(settled.consumed.len(), 1);

    // A rejection reported for an attempt whose event is in the room: the
    // event wins, and the uploads are consumed, not kept for a retry.
    let rejected = Txn::new(account_id);
    let (send_id, attempt) = dispatched(&store, &rejected).await;
    let event_id = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt)),
        now_ms(),
    )
    .await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Failed {
                error_code: "upstream_rejected",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (settled.record.state, settled.record.event_id.as_deref()),
        (MediaSendState::Sent, Some(event_id.as_str()))
    );
    assert_eq!((settled.consumed.len(), settled.released.len()), (1, 0));
    assert!(!settled.record.retry_allowed);

    // Events that do not prove it: another sender, another room, another
    // attempt, another account, a client's own transaction ID, and one from
    // long before the send.
    let unproven = Txn::new(account_id);
    let (send_id, attempt) = dispatched(&store, &unproven).await;
    let txn_id = matrix_transaction_id(send_id, attempt);
    let other_account = signed_in(&store, "media-reconcile-other").await;
    stored_event(
        &store,
        account_id,
        ROOM,
        "@else:localhost",
        Some(&txn_id),
        now_ms(),
    )
    .await;
    stored_event(
        &store,
        account_id,
        "!other:localhost",
        SENDER,
        Some(&txn_id),
        now_ms(),
    )
    .await;
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt + 1)),
        now_ms(),
    )
    .await;
    stored_event(&store, other_account, ROOM, SENDER, Some(&txn_id), now_ms()).await;
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some("m1712345.7"),
        now_ms(),
    )
    .await;
    stored_event(&store, account_id, ROOM, SENDER, None, now_ms()).await;
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&txn_id),
        now_ms() - 3 * 60 * 60 * 1000,
    )
    .await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.record.state, MediaSendState::OutcomeUnknown);
    assert!(settled.record.reconciliation_open);

    // A failure before the marker never looks: nothing was transmitted.
    let early = Txn::new(account_id);
    let original = staged(&store, account_id).await;
    let (send_id, attempt) = early.admit(&store, None, &[original]).await;
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt)),
        now_ms(),
    )
    .await;
    let settled = store
        .settle_media_send(
            send_id,
            attempt,
            MediaSendSettlement::Failed {
                error_code: "x",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.record.state, MediaSendState::Failed);
    assert!(!settled.record.reconciliation_open);
    assert_eq!(settled.released.len(), 1);

    common::cleanup_account(&pool, other_account).await;
    common::cleanup_account(&pool, account_id).await;
}

/// Sync ingest's evidence settles an open `outcome_unknown` send once, and
/// leaves every other send as it is.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn sync_evidence_reconciles_an_open_unknown_send() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;
    let txn = Txn::new(account_id);
    let (send_id, attempt) = unknown(&store, &txn).await;
    let before = record(&store, account_id, send_id).await;
    let evidence = |room_id, sender, attempt, event_id| MediaSendEvidence {
        account_id,
        room_id,
        sender,
        send_id,
        attempt,
        event_id,
    };

    for (what, wrong) in [
        (
            "another sender",
            evidence(ROOM, "@else:localhost", attempt, "$x"),
        ),
        ("another attempt", evidence(ROOM, SENDER, attempt + 1, "$x")),
    ] {
        match store.reconcile_media_send(&wrong).await.unwrap() {
            MediaSendReconciliation::Unchanged(Some(r)) => {
                assert_eq!(r.state, MediaSendState::OutcomeUnknown, "{what}");
                assert_eq!(r.revision, before.revision, "{what}");
            }
            other => panic!("{what}: {other:?}"),
        }
    }
    assert!(matches!(
        store
            .reconcile_media_send(&evidence("!other:localhost", SENDER, attempt, "$x"))
            .await
            .unwrap(),
        MediaSendReconciliation::Unchanged(None)
    ));
    assert!(matches!(
        store
            .reconcile_media_send(&MediaSendEvidence {
                account_id: Uuid::new_v4(),
                ..evidence(ROOM, SENDER, attempt, "$x")
            })
            .await
            .unwrap(),
        MediaSendReconciliation::Unchanged(None)
    ));

    let MediaSendReconciliation::Reconciled(sent) = store
        .reconcile_media_send(&evidence(ROOM, SENDER, attempt, "$seen"))
        .await
        .unwrap()
    else {
        panic!("reconciled");
    };
    assert_eq!(sent.state, MediaSendState::Sent);
    assert_eq!(sent.event_id.as_deref(), Some("$seen"));
    assert!(!sent.reconciliation_open);
    assert_eq!(sent.revision, before.revision + 1);
    let status = sent.status().unwrap();
    assert_eq!(status.state.as_str(), "sent");
    assert_eq!(status.event_id.as_deref(), Some("$seen"));

    // Seen again, as on a replayed sync: nothing changes.
    match store
        .reconcile_media_send(&evidence(ROOM, SENDER, attempt, "$seen"))
        .await
        .unwrap()
    {
        MediaSendReconciliation::Unchanged(Some(r)) => {
            assert_eq!((r.state, r.revision), (MediaSendState::Sent, sent.revision));
        }
        other => panic!("{other:?}"),
    }

    // An attempt still sending notes the event for its worker, without a
    // change clients see. No event row was stored, as when ingest's write
    // failed, and the settlement is `sent` all the same.
    let running = Txn::new(account_id);
    let (running_id, running_attempt) = dispatched(&store, &running).await;
    let revision = record(&store, account_id, running_id).await.revision;
    match store
        .reconcile_media_send(&MediaSendEvidence {
            send_id: running_id,
            ..evidence(ROOM, SENDER, running_attempt, "$running")
        })
        .await
        .unwrap()
    {
        MediaSendReconciliation::Observed(r) => {
            assert_eq!((r.state, r.revision), (MediaSendState::Sending, revision));
            assert_eq!(r.event_id, None);
        }
        other => panic!("{other:?}"),
    }
    let settled = store
        .settle_media_send(
            running_id,
            running_attempt,
            MediaSendSettlement::OutcomeUnknown,
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (settled.record.state, settled.record.event_id.as_deref()),
        (MediaSendState::Sent, Some("$running"))
    );
    assert!(!settled.record.reconciliation_open);
    assert_eq!(settled.consumed.len(), 1);
    // A rejection reported for such an attempt is overridden the same way.
    let rejected = Txn::new(account_id);
    let (rejected_id, rejected_attempt) = dispatched(&store, &rejected).await;
    assert!(matches!(
        store
            .reconcile_media_send(&MediaSendEvidence {
                send_id: rejected_id,
                ..evidence(ROOM, SENDER, rejected_attempt, "$rejected")
            })
            .await
            .unwrap(),
        MediaSendReconciliation::Observed(_)
    ));
    let settled = store
        .settle_media_send(
            rejected_id,
            rejected_attempt,
            MediaSendSettlement::Failed {
                error_code: "rate_limited",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (settled.record.state, settled.record.event_id.as_deref()),
        (MediaSendState::Sent, Some("$rejected"))
    );
    assert_eq!((settled.consumed.len(), settled.released.len()), (1, 0));

    // A closed reconciliation stays closed.
    let closed = Txn::new(account_id);
    let (closed_id, closed_attempt) = unknown(&store, &closed).await;
    sqlx_core::query::query(
        "UPDATE media_sends SET reconciliation_open = false WHERE send_id = $1",
    )
    .bind(closed_id)
    .execute(&pool)
    .await
    .unwrap();
    match store
        .reconcile_media_send(&MediaSendEvidence {
            send_id: closed_id,
            ..evidence(ROOM, SENDER, closed_attempt, "$late")
        })
        .await
        .unwrap()
    {
        MediaSendReconciliation::Unchanged(Some(r)) => {
            assert_eq!(r.state, MediaSendState::OutcomeUnknown);
            assert!(!r.reconciliation_open);
        }
        other => panic!("{other:?}"),
    }

    common::cleanup_account(&pool, account_id).await;
}

/// The sweep settles each open `outcome_unknown` send whose event is stored,
/// for one account or for every account, and nothing else.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_sweep_reconciles_stored_events_of_open_unknown_sends() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;
    let other_account = signed_in(&store, "media-reconcile-other").await;

    let found = Txn::new(account_id);
    let (found_id, found_attempt) = unknown(&store, &found).await;
    let found_event = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(found_id, found_attempt)),
        now_ms(),
    )
    .await;
    let missing = Txn::new(account_id);
    let (missing_id, _) = unknown(&store, &missing).await;
    let closed = Txn::new(account_id);
    let (closed_id, closed_attempt) = unknown(&store, &closed).await;
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(closed_id, closed_attempt)),
        now_ms(),
    )
    .await;
    sqlx_core::query::query(
        "UPDATE media_sends SET reconciliation_open = false WHERE send_id = $1",
    )
    .bind(closed_id)
    .execute(&pool)
    .await
    .unwrap();
    let rejected = Txn::new(account_id);
    let (rejected_id, rejected_attempt) = rejected_after_marker(&store, &rejected).await;
    let rejected_event = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(rejected_id, rejected_attempt)),
        now_ms(),
    )
    .await;
    let early = Txn::new(account_id);
    let early_upload = staged(&store, account_id).await;
    let (early_id, early_attempt) = early.admit(&store, None, &[early_upload]).await;
    store
        .settle_media_send(
            early_id,
            early_attempt,
            MediaSendSettlement::Failed {
                error_code: "upload_failed",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .unwrap();
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(early_id, early_attempt)),
        now_ms(),
    )
    .await;
    let elsewhere = Txn::new(other_account);
    let (elsewhere_id, elsewhere_attempt) = unknown(&store, &elsewhere).await;
    stored_event(
        &store,
        other_account,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(elsewhere_id, elsewhere_attempt)),
        now_ms(),
    )
    .await;
    let before = record(&store, account_id, found_id).await.revision;

    let swept = store
        .reconcile_media_sends_from_events(Some(account_id))
        .await
        .unwrap();
    let mut swept_ids = swept.iter().map(|r| r.send_id).collect::<Vec<_>>();
    swept_ids.sort();
    let mut expected = vec![found_id, rejected_id];
    expected.sort();
    assert_eq!(swept_ids, expected);
    let rejected_now = swept.iter().find(|r| r.send_id == rejected_id).unwrap();
    assert_eq!(
        (rejected_now.state, rejected_now.event_id.as_deref()),
        (MediaSendState::Sent, Some(rejected_event.as_str()))
    );
    assert!(!rejected_now.retry_allowed);
    assert_eq!(rejected_now.error_code, None);
    let early_now = record(&store, account_id, early_id).await;
    assert_eq!(
        (early_now.state, early_now.reconciliation_open),
        (MediaSendState::Failed, false)
    );
    let sent = swept.iter().find(|r| r.send_id == found_id).unwrap();
    assert_eq!(sent.state, MediaSendState::Sent);
    assert_eq!(sent.event_id.as_deref(), Some(found_event.as_str()));
    assert!(!sent.reconciliation_open);
    assert_eq!(sent.revision, before + 1);
    assert_eq!(
        record(&store, account_id, missing_id).await.state,
        MediaSendState::OutcomeUnknown
    );
    let closed_now = record(&store, account_id, closed_id).await;
    assert_eq!(
        (closed_now.state, closed_now.reconciliation_open),
        (MediaSendState::OutcomeUnknown, false)
    );
    assert!(store
        .reconcile_media_sends_from_events(Some(account_id))
        .await
        .unwrap()
        .is_empty());

    // Every account: the other account's send now, and only it.
    let swept = store.reconcile_media_sends_from_events(None).await.unwrap();
    assert!(swept.iter().any(|r| r.send_id == elsewhere_id));
    assert!(swept
        .iter()
        .all(|r| r.send_id != missing_id && r.send_id != closed_id));

    common::cleanup_account(&pool, other_account).await;
    common::cleanup_account(&pool, account_id).await;
}

/// Boot recovery settles an attempt interrupted after its marker as `sent`
/// when its event is stored, and sweeps up stored events of sends that
/// were already `outcome_unknown`.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn boot_recovery_settles_dispatched_attempts_with_stored_events_as_sent() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;

    let interrupted = Txn::new(account_id);
    let (interrupted_id, interrupted_attempt) = dispatched(&store, &interrupted).await;
    let interrupted_event = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(interrupted_id, interrupted_attempt)),
        now_ms(),
    )
    .await;
    let earlier = Txn::new(account_id);
    let (earlier_id, earlier_attempt) = unknown(&store, &earlier).await;
    let earlier_event = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(earlier_id, earlier_attempt)),
        now_ms(),
    )
    .await;

    let recovery = store.recover_media_sends(QUEUE, RETENTION).await.unwrap();
    let settled = recovery
        .dispatched
        .iter()
        .find(|s| s.record.send_id == interrupted_id)
        .expect("settled at boot");
    assert_eq!(settled.record.state, MediaSendState::Sent);
    assert_eq!(
        settled.record.event_id.as_deref(),
        Some(interrupted_event.as_str())
    );
    assert_eq!(settled.consumed.len(), 1);
    let reconciled = recovery
        .reconciled
        .iter()
        .find(|r| r.send_id == earlier_id)
        .expect("reconciled at boot");
    assert_eq!(reconciled.event_id.as_deref(), Some(earlier_event.as_str()));

    common::cleanup_account(&pool, account_id).await;
}

/// The race the row lock closes: a settlement that looked for the event
/// before ingest stored it holds the send's lock while ingest reconciles.
/// Ingest waits for it and reconciles the `outcome_unknown` it leaves,
/// rather than seeing `sending` and leaving the send unknown.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn sync_evidence_waits_for_a_settlement_in_progress() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;
    let txn = Txn::new(account_id);
    let (send_id, attempt) = dispatched(&store, &txn).await;

    // The settlement's transaction: lock, find no event, then settle.
    let mut settling = pool.begin().await.unwrap();
    sqlx_core::query::query("SELECT send_id FROM media_sends WHERE send_id = $1 FOR UPDATE")
        .bind(send_id)
        .execute(&mut *settling)
        .await
        .unwrap();
    let reconcile = tokio::spawn({
        let store = store.clone();
        async move {
            store
                .reconcile_media_send(&MediaSendEvidence {
                    account_id,
                    room_id: ROOM,
                    sender: SENDER,
                    send_id,
                    attempt,
                    event_id: "$raced",
                })
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!reconcile.is_finished(), "waits for the settlement's lock");
    sqlx_core::query::query(
        "UPDATE media_sends SET state = 'outcome_unknown', reconciliation_open = true, \
           settled_at = now(), revision = revision + 1 WHERE send_id = $1",
    )
    .bind(send_id)
    .execute(&mut *settling)
    .await
    .unwrap();
    settling.commit().await.unwrap();

    let MediaSendReconciliation::Reconciled(sent) = reconcile.await.unwrap().unwrap() else {
        panic!("reconciled after the settlement");
    };
    assert_eq!(sent.state, MediaSendState::Sent);
    assert_eq!(sent.event_id.as_deref(), Some("$raced"));

    common::cleanup_account(&pool, account_id).await;
}

/// A rejection reported after the dispatch marker, then the event arrives:
/// the send becomes `sent` and takes no retry, whether ingest records the
/// event, a retry is being admitted when it does, or the retry finds the
/// stored event first.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_event_after_a_rejection_settles_it_sent_and_ends_its_retries() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;
    let evidence = |send_id, attempt, event_id| MediaSendEvidence {
        account_id,
        room_id: ROOM,
        sender: SENDER,
        send_id,
        attempt,
        event_id,
    };

    // Ingest sees the event after the rejection was recorded.
    let seen = Txn::new(account_id);
    let (send_id, attempt) = rejected_after_marker(&store, &seen).await;
    let before = record(&store, account_id, send_id).await.revision;
    let MediaSendReconciliation::Reconciled(sent) = store
        .reconcile_media_send(&evidence(send_id, attempt, "$late"))
        .await
        .unwrap()
    else {
        panic!("reconciled");
    };
    assert_eq!(
        (sent.state, sent.event_id.as_deref()),
        (MediaSendState::Sent, Some("$late"))
    );
    assert_eq!(
        (sent.error_code.as_deref(), sent.retry_allowed),
        (None, false)
    );
    assert!(!sent.reconciliation_open);
    assert_eq!(sent.revision, before + 1);
    let retry_upload = staged(&store, account_id).await;
    assert!(matches!(
        seen.begin(&store, Some(attempt), &[retry_upload]).await,
        MediaSendAdmission::Existing(r) if r.state == MediaSendState::Sent
    ));
    assert_eq!(
        upload_row(&pool, retry_upload).await,
        Some(("staged".into(), None))
    );

    // A retry is being admitted when ingest sees the event: it is called
    // off, its claims released, and accepting it finds nothing.
    let racing = Txn::new(account_id);
    let (send_id, attempt) = rejected_after_marker(&store, &racing).await;
    let retry_upload = staged(&store, account_id).await;
    let MediaSendAdmission::Reserved {
        attempt: retry_attempt,
        ..
    } = racing.begin(&store, Some(attempt), &[retry_upload]).await
    else {
        panic!("retry reserved");
    };
    assert_eq!(
        upload_row(&pool, retry_upload).await,
        Some(("sending".into(), Some(send_id)))
    );
    let MediaSendReconciliation::Reconciled(sent) = store
        .reconcile_media_send(&evidence(send_id, attempt, "$during"))
        .await
        .unwrap()
    else {
        panic!("reconciled");
    };
    assert_eq!(sent.state, MediaSendState::Sent);
    assert_eq!(sent.provisional, None);
    assert_eq!(
        upload_row(&pool, retry_upload).await,
        Some(("staged".into(), None))
    );
    let request = serde_json::json!({ "upload_id": retry_upload });
    assert!(store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt: retry_attempt,
            identity: &racing.identity,
            request: &request,
            thumbnail: None,
            queue_window: QUEUE,
        })
        .await
        .unwrap()
        .is_none());
    assert!(!store
        .abandon_media_send_admission(send_id, retry_attempt)
        .await
        .unwrap());
    assert_eq!(
        record(&store, account_id, send_id).await.state,
        MediaSendState::Sent
    );

    // The event was stored but ingest did not record it, and a retry comes
    // first: admission finds the event and reserves nothing.
    let unrecorded = Txn::new(account_id);
    let (send_id, attempt) = rejected_after_marker(&store, &unrecorded).await;
    let event_id = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt)),
        now_ms(),
    )
    .await;
    let retry_upload = staged(&store, account_id).await;
    let MediaSendAdmission::Reconciled(sent) = unrecorded
        .begin(&store, Some(attempt), &[retry_upload])
        .await
    else {
        panic!("reconciled at admission");
    };
    assert_eq!(
        (sent.state, sent.event_id.as_deref()),
        (MediaSendState::Sent, Some(event_id.as_str()))
    );
    assert_eq!(sent.provisional, None);
    assert_eq!(
        upload_row(&pool, retry_upload).await,
        Some(("staged".into(), None))
    );

    // Without its event, the rejected attempt is retried as before, and the
    // new attempt starts with reconciliation closed.
    let plain = Txn::new(account_id);
    let (send_id, attempt) = rejected_after_marker(&store, &plain).await;
    let retry_upload = staged(&store, account_id).await;
    let (_, second) = plain.admit(&store, Some(attempt), &[retry_upload]).await;
    let now = record(&store, account_id, send_id).await;
    assert_eq!((now.attempt, now.state), (second, MediaSendState::Queued));
    assert!(!now.reconciliation_open);
    // The first attempt's event no longer settles anything.
    assert!(matches!(
        store
            .reconcile_media_send(&evidence(send_id, attempt, "$old"))
            .await
            .unwrap(),
        MediaSendReconciliation::Unchanged(Some(r)) if r.state == MediaSendState::Queued
    ));

    common::cleanup_account(&pool, account_id).await;
}

/// Review finding: one send that fails to reconcile neither stops boot
/// recovery nor drops the sends the sweep already reconciled; it is left
/// open for the next pass.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_send_that_fails_to_reconcile_is_skipped_and_left_open() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-reconcile").await;

    let mut sends = Vec::new();
    for _ in 0..2 {
        let txn = Txn::new(account_id);
        let (send_id, attempt) = unknown(&store, &txn).await;
        let event_id = stored_event(
            &store,
            account_id,
            ROOM,
            SENDER,
            Some(&matrix_transaction_id(send_id, attempt)),
            now_ms(),
        )
        .await;
        sends.push((send_id, event_id));
    }
    let (stuck_id, stuck_event) = sends[0].clone();
    let (reconciled_id, reconciled_event) = sends[1].clone();

    let trigger = format!("reconcile_test_{}", Uuid::new_v4().simple());
    for sql in [
        format!(
            "CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'injected failure' USING ERRCODE = '40P01'; END $$"
        ),
        format!(
            "CREATE TRIGGER {trigger} BEFORE UPDATE ON media_sends FOR EACH ROW \
             WHEN (OLD.send_id = '{stuck_id}') EXECUTE FUNCTION {trigger}()"
        ),
    ] {
        sqlx_core::query::query(&sql).execute(&pool).await.unwrap();
    }
    let recovery = store.recover_media_sends(QUEUE, RETENTION).await;
    for sql in [
        format!("DROP TRIGGER {trigger} ON media_sends"),
        format!("DROP FUNCTION {trigger}()"),
    ] {
        sqlx_core::query::query(&sql).execute(&pool).await.unwrap();
    }
    let recovery = recovery.expect("boot recovery does not fail on one send");
    let reconciled: Vec<_> = recovery
        .reconciled
        .iter()
        .filter(|r| r.account_id == account_id)
        .map(|r| (r.send_id, r.event_id.clone()))
        .collect();
    assert_eq!(reconciled, [(reconciled_id, Some(reconciled_event))]);
    let stuck = record(&store, account_id, stuck_id).await;
    assert_eq!(
        (stuck.state, stuck.reconciliation_open),
        (MediaSendState::OutcomeUnknown, true)
    );

    let swept = store
        .reconcile_media_sends_from_events(Some(account_id))
        .await
        .unwrap();
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].send_id, stuck_id);
    assert_eq!(swept[0].event_id.as_deref(), Some(stuck_event.as_str()));

    common::cleanup_account(&pool, account_id).await;
}

async fn set_state(store: &Store, account_id: Uuid, state: AccountState) {
    store
        .set_account_state(account_id, state)
        .await
        .expect("account state");
}

/// Logout blocks new admissions and new event requests (ADR 0143 section 2):
/// once the account is not `active`, an admission in progress cannot be
/// accepted, and no dispatch marker can be written.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_blocks_acceptance_and_the_dispatch_marker() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-logout").await;

    // Reserved while active, accepted after logout began.
    let upload = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let MediaSendAdmission::Reserved {
        send_id, attempt, ..
    } = txn.begin(&store, None, &[upload]).await
    else {
        panic!("reserved");
    };
    // Started while active, its marker asked for after logout began.
    let original = staged(&store, account_id).await;
    let started = Txn::new(account_id);
    let (started_id, started_attempt) = started.admit(&store, None, &[original]).await;
    store
        .start_media_send(started_id, started_attempt)
        .await
        .unwrap()
        .unwrap();
    store
        .media_send_uploaded(started_id, started_attempt)
        .await
        .unwrap()
        .unwrap();

    set_state(&store, account_id, AccountState::Deactivated).await;
    let request = serde_json::json!({ "upload_id": upload });
    let accepted = store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &txn.identity,
            request: &request,
            thumbnail: None,
            queue_window: QUEUE,
        })
        .await
        .unwrap();
    assert!(accepted.is_none(), "an inactive account accepts nothing");
    assert!(store
        .abandon_media_send_admission(send_id, attempt)
        .await
        .unwrap());
    assert_eq!(
        upload_row(&pool, upload).await,
        Some(("staged".into(), None))
    );
    assert_eq!(
        store
            .mark_media_send_dispatched(started_id, started_attempt)
            .await
            .unwrap(),
        MediaSendMarker::SessionEnded,
        "no marker, so no event request"
    );
    let row = record(&store, account_id, started_id).await;
    assert_eq!(
        (row.state, row.dispatched_attempt),
        (MediaSendState::Sending, None)
    );

    // The gate is the account's state.
    set_state(&store, account_id, AccountState::Active).await;
    assert_eq!(
        store
            .mark_media_send_dispatched(started_id, started_attempt)
            .await
            .unwrap(),
        MediaSendMarker::Written
    );

    common::cleanup_account(&pool, account_id).await;
}

/// Settling at logout (ADR 0143 section 2): queued attempts fail retryably,
/// an attempt still `sending` after its marker becomes `outcome_unknown`, a
/// stored event still settles its send, and every other open send closes
/// for good, its revision bumped. Later evidence changes nothing.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn logout_settles_queued_interrupted_and_open_sends() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-logout").await;

    let queued_upload = staged(&store, account_id).await;
    let (queued_id, _) = Txn::new(account_id)
        .admit(&store, None, &[queued_upload])
        .await;
    let (unknown_id, unknown_attempt) = unknown(&store, &Txn::new(account_id)).await;
    let (rejected_id, _) = rejected_after_marker(&store, &Txn::new(account_id)).await;
    let (seen_id, seen_attempt) = unknown(&store, &Txn::new(account_id)).await;
    let seen_event = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(seen_id, seen_attempt)),
        now_ms(),
    )
    .await;
    let (sending_id, _) = dispatched(&store, &Txn::new(account_id)).await;
    // A worker still rebuilding one attempt, and one short of its marker.
    let uploading_upload = staged(&store, account_id).await;
    let (uploading_id, uploading_attempt) = Txn::new(account_id)
        .admit(&store, None, &[uploading_upload])
        .await;
    store
        .start_media_send(uploading_id, uploading_attempt)
        .await
        .unwrap()
        .unwrap();
    let unmarked_upload = staged(&store, account_id).await;
    let (unmarked_id, unmarked_attempt) = Txn::new(account_id)
        .admit(&store, None, &[unmarked_upload])
        .await;
    store
        .start_media_send(unmarked_id, unmarked_attempt)
        .await
        .unwrap()
        .unwrap();
    store
        .media_send_uploaded(unmarked_id, unmarked_attempt)
        .await
        .unwrap()
        .unwrap();
    let mut revisions = Vec::new();
    for id in [unknown_id, rejected_id] {
        revisions.push((id, record(&store, account_id, id).await.revision));
    }

    // Nothing happens while the account is active.
    let idle = store
        .settle_media_sends_at_logout(account_id, RETENTION)
        .await
        .unwrap();
    assert!(
        idle.failed.is_empty()
            && idle.interrupted.is_empty()
            && idle.reconciled.is_empty()
            && idle.closed.is_empty()
    );
    assert!(
        record(&store, account_id, unknown_id)
            .await
            .reconciliation_open
    );

    set_state(&store, account_id, AccountState::Deactivated).await;
    let logout = store
        .settle_media_sends_at_logout(account_id, RETENTION)
        .await
        .unwrap();

    let mut failed_ids: Vec<Uuid> = logout.failed.iter().map(|s| s.record.send_id).collect();
    failed_ids.sort();
    let mut expected = vec![queued_id, uploading_id, unmarked_id];
    expected.sort();
    assert_eq!(failed_ids, expected);
    for failed in &logout.failed {
        assert_eq!(failed.record.state, MediaSendState::Failed);
        assert_eq!(
            failed.record.error_code.as_deref(),
            Some("account_unavailable")
        );
        assert!(failed.record.retry_allowed, "a retry after login runs");
        assert!(!failed.record.reconciliation_open);
    }
    for upload in [queued_upload, uploading_upload, unmarked_upload] {
        assert_eq!(
            upload_row(&pool, upload).await,
            Some(("staged".into(), None))
        );
    }
    // A worker that settles late finds nothing to settle.
    assert!(store
        .settle_media_send(
            unmarked_id,
            unmarked_attempt,
            MediaSendSettlement::Failed {
                error_code: "internal",
                retry_allowed: true,
            },
            RETENTION,
        )
        .await
        .unwrap()
        .is_none());

    assert_eq!(logout.interrupted.len(), 1);
    let interrupted = &logout.interrupted[0];
    assert_eq!(interrupted.record.send_id, sending_id);
    assert_eq!(interrupted.record.state, MediaSendState::OutcomeUnknown);
    assert_eq!(interrupted.consumed.len(), 1);

    // The stored event was seen before logout: it settles its send.
    let seen = record(&store, account_id, seen_id).await;
    assert_eq!(seen.state, MediaSendState::Sent);
    assert_eq!(seen.event_id.as_deref(), Some(seen_event.as_str()));
    let reconciled: Vec<Uuid> = logout.reconciled.iter().map(|r| r.send_id).collect();
    assert_eq!(reconciled, [seen_id]);

    let mut closed: Vec<Uuid> = logout.closed.iter().map(|r| r.send_id).collect();
    closed.sort();
    let mut expected = vec![unknown_id, rejected_id, sending_id];
    expected.sort();
    assert_eq!(closed, expected);
    for (id, revision) in revisions {
        let row = record(&store, account_id, id).await;
        assert!(!row.reconciliation_open);
        assert_eq!(
            row.revision,
            revision + 1,
            "closing is a change clients see"
        );
        let status = row.status().unwrap();
        assert!(!status.reconciliation_open);
    }

    // Closed for good: evidence after logout changes nothing.
    let late = MediaSendEvidence {
        account_id,
        room_id: ROOM,
        sender: SENDER,
        send_id: unknown_id,
        attempt: unknown_attempt,
        event_id: "$late",
    };
    match store.reconcile_media_send(&late).await.unwrap() {
        MediaSendReconciliation::Unchanged(Some(r)) => {
            assert_eq!(r.state, MediaSendState::OutcomeUnknown);
        }
        other => panic!("{other:?}"),
    }
    stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(unknown_id, unknown_attempt)),
        now_ms(),
    )
    .await;
    assert!(store
        .reconcile_media_sends_from_events(Some(account_id))
        .await
        .unwrap()
        .is_empty());
    // A new session does not reopen it, and settling again is a no-op.
    set_state(&store, account_id, AccountState::Active).await;
    assert!(
        !record(&store, account_id, unknown_id)
            .await
            .reconciliation_open
    );
    set_state(&store, account_id, AccountState::Deactivated).await;
    let again = store
        .settle_media_sends_at_logout(account_id, RETENTION)
        .await
        .unwrap();
    assert!(again.failed.is_empty() && again.interrupted.is_empty() && again.closed.is_empty());

    common::cleanup_account(&pool, account_id).await;
}

/// Closing never loses evidence already stored: a send whose event is in
/// the store stays open for the sweep to settle.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn closing_leaves_a_send_with_a_stored_event_open() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-logout").await;
    let (send_id, attempt) = unknown(&store, &Txn::new(account_id)).await;
    let event_id = stored_event(
        &store,
        account_id,
        ROOM,
        SENDER,
        Some(&matrix_transaction_id(send_id, attempt)),
        now_ms(),
    )
    .await;

    set_state(&store, account_id, AccountState::Deactivated).await;
    assert!(store
        .close_media_send_reconciliation(Some(account_id))
        .await
        .unwrap()
        .is_empty());
    assert!(
        record(&store, account_id, send_id)
            .await
            .reconciliation_open
    );
    let swept = store
        .reconcile_media_sends_from_events(Some(account_id))
        .await
        .unwrap();
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].event_id.as_deref(), Some(event_id.as_str()));

    common::cleanup_account(&pool, account_id).await;
}

/// Boot finishes a logout a restart interrupted (ADR 0143 section 2): for
/// an account that is not `active`, attempts it would have queued again
/// fail, an attempt after its marker becomes `outcome_unknown`, and every
/// open send closes. An active account's sends are left as they were.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn boot_recovery_finishes_an_interrupted_logout() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let gone = signed_in(&store, "media-logout").await;
    let live = signed_in(&store, "media-logout").await;

    let queued_upload = staged(&store, gone).await;
    let (queued_id, _) = Txn::new(gone).admit(&store, None, &[queued_upload]).await;
    let uploading_upload = staged(&store, gone).await;
    let (uploading_id, uploading_attempt) = Txn::new(gone)
        .admit(&store, None, &[uploading_upload])
        .await;
    store
        .start_media_send(uploading_id, uploading_attempt)
        .await
        .unwrap()
        .unwrap();
    let (sending_id, _) = dispatched(&store, &Txn::new(gone)).await;
    let (unknown_id, _) = unknown(&store, &Txn::new(gone)).await;

    let (live_unknown, _) = unknown(&store, &Txn::new(live)).await;
    let live_upload = staged(&store, live).await;
    let (live_uploading, live_attempt) = Txn::new(live).admit(&store, None, &[live_upload]).await;
    store
        .start_media_send(live_uploading, live_attempt)
        .await
        .unwrap()
        .unwrap();

    set_state(&store, gone, AccountState::Deactivated).await;
    let recovery = store.recover_media_sends(QUEUE, RETENTION).await.unwrap();

    let mut failed: Vec<Uuid> = recovery
        .logged_out
        .failed
        .iter()
        .filter(|s| s.record.account_id == gone)
        .map(|s| s.record.send_id)
        .collect();
    failed.sort();
    let mut expected = vec![queued_id, uploading_id];
    expected.sort();
    assert_eq!(failed, expected);
    for id in [queued_id, uploading_id] {
        let row = record(&store, gone, id).await;
        assert_eq!(row.state, MediaSendState::Failed);
        assert_eq!(row.error_code.as_deref(), Some("account_unavailable"));
        assert!(row.retry_allowed);
    }
    assert!(
        recovery.requeued.iter().all(|r| r.account_id != gone),
        "a failed attempt is not reported as queued"
    );
    let mut closed: Vec<Uuid> = recovery
        .logged_out
        .closed
        .iter()
        .filter(|r| r.account_id == gone)
        .map(|r| r.send_id)
        .collect();
    closed.sort();
    let mut expected = vec![sending_id, unknown_id];
    expected.sort();
    assert_eq!(closed, expected);
    let sending = record(&store, gone, sending_id).await;
    assert_eq!(
        (sending.state, sending.reconciliation_open),
        (MediaSendState::OutcomeUnknown, false)
    );

    assert!(record(&store, live, live_unknown).await.reconciliation_open);
    assert_eq!(
        record(&store, live, live_uploading).await.state,
        MediaSendState::Queued
    );
    assert!(recovery
        .requeued
        .iter()
        .any(|r| r.send_id == live_uploading));

    common::cleanup_account(&pool, gone).await;
    common::cleanup_account(&pool, live).await;
}

/// A logout and a login can both finish while an admission validates its
/// uploads, or while an attempt prepares its event. The account is `active`
/// again, but on a new device: the old session's admission is not accepted,
/// and its attempt writes no marker.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn an_earlier_session_accepts_and_dispatches_nothing() {
    let store = common::migrated_store().await;
    let pool = common::raw_pool().await;
    let account_id = signed_in(&store, "media-logout").await;

    let upload = staged(&store, account_id).await;
    let txn = Txn::new(account_id);
    let MediaSendAdmission::Reserved {
        send_id, attempt, ..
    } = txn.begin(&store, None, &[upload]).await
    else {
        panic!("reserved");
    };
    let original = staged(&store, account_id).await;
    let started = Txn::new(account_id);
    let (started_id, started_attempt) = started.admit(&store, None, &[original]).await;
    store
        .start_media_send(started_id, started_attempt)
        .await
        .unwrap()
        .unwrap();
    store
        .media_send_uploaded(started_id, started_attempt)
        .await
        .unwrap()
        .unwrap();

    // Logout, then login on a new device.
    set_state(&store, account_id, AccountState::Deactivated).await;
    sign_in(&store, account_id, "NEWDEVICE").await;
    set_state(&store, account_id, AccountState::Active).await;

    let request = serde_json::json!({ "upload_id": upload });
    let accepted = store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &txn.identity,
            request: &request,
            thumbnail: None,
            queue_window: QUEUE,
        })
        .await
        .unwrap();
    assert!(accepted.is_none(), "the old device's admission");
    assert_eq!(
        store
            .mark_media_send_dispatched(started_id, started_attempt)
            .await
            .unwrap(),
        MediaSendMarker::SessionEnded,
        "the old device's attempt"
    );

    // The new session's admission is accepted.
    let accepted = store
        .accept_media_send(&MediaSendAcceptance {
            send_id,
            attempt,
            identity: &identity("NEWDEVICE"),
            request: &request,
            thumbnail: None,
            queue_window: QUEUE,
        })
        .await
        .unwrap()
        .expect("the current device's admission");
    assert_eq!(accepted.identity.device_id, "NEWDEVICE");

    common::cleanup_account(&pool, account_id).await;
}
