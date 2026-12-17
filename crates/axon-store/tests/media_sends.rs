//! Integration tests for asynchronous media-send records (ADR 0143 section 2,
//! issue 1463).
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

use axon_store::{
    MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest, MediaSendConflict,
    MediaSendIdentity, MediaSendSettlement, MediaSendState, MediaSendThumbnail, MediaUploadKind,
    MediaUploadState, NewMediaUpload, Store,
};
use chrono::Utc;
use common::test_account;
use sqlx_core::row::Row;
use uuid::Uuid;

const ROOM: &str = "!room:localhost";
const QUEUE: Duration = Duration::from_secs(15 * 60);
const RETENTION: Duration = Duration::from_secs(15 * 60);

fn identity(device: &str) -> MediaSendIdentity {
    MediaSendIdentity {
        matrix_user_id: "@sender:localhost".into(),
        homeserver_url: "https://hs.example.org".into(),
        device_id: device.into(),
    }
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;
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

    assert!(
        !store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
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
    assert!(store
        .mark_media_send_dispatched(send_id, attempt)
        .await
        .unwrap());
    assert!(
        !store
            .mark_media_send_dispatched(send_id, attempt)
            .await
            .unwrap(),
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send").await;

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
    assert!(store
        .mark_media_send_dispatched(dispatched_id, b)
        .await
        .unwrap());

    // The legacy reset runs too and must not steal job claims.
    store.reconcile_sending_media_uploads().await.unwrap();
    assert_eq!(
        upload_row(&pool, uploading_upload).await,
        Some(("sending".into(), Some(uploading_id)))
    );

    let recovery = store.recover_media_sends(QUEUE).await.unwrap();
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
        .unknown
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
    let account_id = test_account(&store, "media-send").await;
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
    let account_id = test_account(&store, "media-send-lookup").await;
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
