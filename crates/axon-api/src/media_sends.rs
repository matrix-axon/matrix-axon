//! Asynchronous media sends (ADR 0143 sections 1, 2 and 5; issue 1463).
//!
//! [`MediaSends`] admits a send, queues it, and runs it on a worker:
//!
//! - **Admission** reserves the client's transaction and claims every upload
//!   it names in one store transaction, validates the claimed uploads outside
//!   that transaction, then commits the job and answers `202`. It runs in a
//!   task of its own, so a client that disconnects cannot strand a claim, and
//!   it takes one of [`MAX_ACTIVE_SENDS`] slots before claiming anything. A
//!   replay of a request still being admitted waits for that admission and
//!   then answers as the store does.
//! - **The queue** holds accepted attempts in memory, by account, and hands
//!   them out in turn across accounts whose sync is ready. The store's
//!   `queued` rows are its truth: a periodic pass adopts any it lacks, drops
//!   any the store no longer queues, and fails attempts whose queue deadline
//!   passed. An attempt keeps its slot for as long as its row is queued.
//! - **A worker** claims an attempt once (`queued` → `uploading`), rebuilds the
//!   send from the stored request, and hands it to the SDK gateway with a
//!   ledger over the store, which commits the dispatch marker before the
//!   event request. It settles the job and its uploads in one transaction and
//!   removes consumed files.
//!
//! Every change a client can see goes out as `media_send.updated`.
//!
//! An `outcome_unknown` send becomes `sent` when its event turns up with its
//! Matrix transaction ID (ADR 0143 section 2): sync ingest records that as
//! it stores the event, settling an attempt finds an event stored already,
//! and the maintenance pass sweeps up any stored event whose reconciliation
//! was not recorded.
//!
//! Logging an account out stops its sends at the dispatch boundary
//! ([`MediaSends::stop_account`]): its auth resends are refused, its queued
//! attempts fail, and its running ones are cancelled and settled, an attempt
//! past its dispatch marker as `outcome_unknown`. The account lifecycle then
//! waits a few seconds for sync to bring back their events and closes
//! reconciliation on the rest (ADR 0143 section 2).
//!
//! The slots count admissions in progress, queued attempts and running ones.
//! Shared state and its owners: `slots` (a counter behind a mutex, released by
//! [`Slot`]'s `Drop`), `queue` (the dispatcher pops, admission and the
//! maintenance pass push and prune), `admissions` (each admission
//! registers itself and its guard removes it) and `stopping` (a logout's
//! [`MediaSends::stop_account`] adds its account and its guard removes it).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axon_core::link_preview::LinkPreview;
use axon_core::media_attempt::{
    failure_codes as code, LedgerError, LedgerFuture, MediaAttempt, MediaAttemptFailure,
    MediaAttemptOutcome, MediaSendLedger, MediaSendStatus, MediaSendsAtLogout,
};
use axon_core::{Formatted, LiveFrame, MediaThumbnail, Relation};
use axon_store::{
    AccountState, MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest,
    MediaSendConflict, MediaSendIdentity, MediaSendJob, MediaSendLogout, MediaSendMarker,
    MediaSendRecord, MediaSendSettlement, MediaSendState, MediaSendThumbnail, MediaUpload,
    SettledMediaSend, Store, StoreError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, watch, Notify, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::dto::{LinkPreviewRequest, SendMediaInfo, SendMediaRequest};
use crate::response::ApiError;
use crate::routes::media_send::{
    check_kind, claimed_attachment, inspect_image, send_kind, FileLease, MediaFields,
    CLIENT_THUMBNAIL_BUDGET,
};
use crate::sender::MessageSender;
use crate::sync_state::SyncStateProvider;
use crate::uploads::{SendThumbnail, StageUploadError, StagedUploadService};

/// Sends admitted, queued or running at once, across every account (ADR 0143
/// section 5).
pub const MAX_ACTIVE_SENDS: usize = 16;
/// How long an accepted attempt may wait for a worker before it fails as a
/// retryable `queue_timeout` (ADR 0143 section 5).
pub const QUEUE_WINDOW: Duration = Duration::from_secs(15 * 60);
/// The longest a failed attempt's uploads stay staged for its retry (ADR 0143
/// section 6).
pub const RETRY_RETENTION: Duration = axon_core::media_attempt::RETRY_RETENTION;
/// What `Retry-After` asks of a client refused for lack of a slot.
const FULL_RETRY_AFTER_SECS: u32 = 10;
/// A backstop on checking an admission's claimed uploads. Each check has a
/// bound of its own (the client thumbnail 5 s, each preview image the
/// staging permit wait and its decode), so this is reached only by a disk or
/// database that stopped answering.
const ADMISSION_BACKSTOP: Duration = Duration::from_secs(120);
/// The longest a replay waits for the admission it joined. Longer than the
/// admission's own backstop, so a replay normally sees how it ended.
const JOIN_WAIT: Duration = Duration::from_secs(150);
/// How often queue deadlines are enforced and the queue is reconciled with the
/// store.
const MAINTENANCE_EVERY: Duration = Duration::from_secs(15);
/// How often the dispatcher looks again at queued work whose account was not
/// ready.
const NOT_READY_POLL: Duration = Duration::from_secs(1);
/// How long a worker waits before giving back an attempt it could not start.
const START_BACKOFF: Duration = Duration::from_secs(1);
/// How long to wait after the first failure to settle an attempt, doubling up
/// to [`SETTLE_BACKOFF_MAX`].
const SETTLE_BACKOFF: Duration = Duration::from_millis(250);
const SETTLE_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// How long a logout waits for the account's cancelled attempts to settle.
/// Each settles in one store transaction once cancelled; this bounds a store
/// that does not answer.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// The stored request's format version.
const REQUEST_VERSION: u32 = 1;

/// The validated request an accepted attempt runs, as the job's `request`
/// column keeps it. Versioned, so a later release can tell what an earlier
/// one accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredRequest {
    pub v: u32,
    pub upload_id: Uuid,
    /// The caption; `None` for none, including an empty one.
    #[serde(default)]
    pub caption: Option<String>,
    /// The caption as HTML (`org.matrix.custom.html`, the only format).
    #[serde(default)]
    pub formatted_body: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub thread_root: Option<String>,
    #[serde(default)]
    pub width: Option<u64>,
    #[serde(default)]
    pub height: Option<u64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub thumbnail_upload_id: Option<Uuid>,
    /// `None` without `url_previews`, which is not the same as `[]`.
    #[serde(default)]
    pub url_previews: Option<Vec<LinkPreviewRequest>>,
}

impl From<&SendMediaRequest> for StoredRequest {
    fn from(r: &SendMediaRequest) -> Self {
        let info = r.info.clone().unwrap_or_default();
        Self {
            v: REQUEST_VERSION,
            upload_id: r.upload_id,
            caption: r.caption.clone().filter(|c| !c.is_empty()),
            formatted_body: r.formatted_body.clone(),
            reply_to: r.reply_to.clone(),
            thread_root: r.thread_root.clone(),
            width: info.width,
            height: info.height,
            duration_ms: info.duration_ms,
            thumbnail_upload_id: r.thumbnail_upload_id,
            url_previews: r.url_previews.clone(),
        }
    }
}

impl StoredRequest {
    /// Whether any text holds a NUL, which PostgreSQL's `jsonb` cannot store.
    pub fn has_nul(&self) -> bool {
        fn any(value: &serde_json::Value) -> bool {
            match value {
                serde_json::Value::String(text) => text.contains('\0'),
                serde_json::Value::Array(items) => items.iter().any(any),
                serde_json::Value::Object(fields) => fields.values().any(any),
                _ => false,
            }
        }
        serde_json::to_value(self).is_ok_and(|value| any(&value))
    }

    /// Every upload the request names, in the order the store claims them:
    /// the original, the client thumbnail, then each preview's image.
    pub fn upload_ids(&self) -> Vec<Uuid> {
        std::iter::once(self.upload_id)
            .chain(self.thumbnail_upload_id)
            .chain(
                self.url_previews
                    .iter()
                    .flatten()
                    .filter_map(|p| p.image_upload_id),
            )
            .collect()
    }

    fn info(&self) -> Option<SendMediaInfo> {
        (self.width.is_some() || self.height.is_some() || self.duration_ms.is_some()).then_some(
            SendMediaInfo {
                width: self.width,
                height: self.height,
                duration_ms: self.duration_ms,
            },
        )
    }

    fn fields(&self) -> MediaFields {
        MediaFields {
            upload_id: self.upload_id,
            info: self.info(),
            thumbnail_upload_id: self.thumbnail_upload_id,
            txn_id: None,
            fingerprint: 0,
        }
    }

    fn relation(&self) -> Relation<'_> {
        Relation {
            reply_to: self.reply_to.as_deref(),
            thread_root: self.thread_root.as_deref(),
        }
    }

    fn formatted(&self) -> Option<Formatted<'_>> {
        self.formatted_body.as_deref().map(|body| Formatted {
            format: "org.matrix.custom.html",
            body,
        })
    }
}

/// The canonical fingerprint of a send-media request (ADR 0143 section 2):
/// SHA-256 over its typed message and formatting fields, relation, declared
/// `info`, whether it has a client thumbnail, and its ordered previews with
/// whether each has an image. Upload ids and `retry_of` are outside it, so a
/// retry with replacement uploads of the same files matches. An omitted
/// `url_previews` differs from `[]`; an empty caption is no caption, and an
/// `info` with no field is no `info`, as the send treats them.
pub(crate) fn fingerprint(r: &SendMediaRequest) -> [u8; 32] {
    #[derive(Serialize)]
    struct Canonical<'a> {
        caption: Option<&'a str>,
        format: Option<&'a str>,
        formatted_body: Option<&'a str>,
        reply_to: Option<&'a str>,
        thread_root: Option<&'a str>,
        info: Option<[Option<u64>; 3]>,
        thumbnail: bool,
        previews: Option<Vec<Preview<'a>>>,
    }
    #[derive(Serialize)]
    struct Preview<'a> {
        matched_url: &'a str,
        title: Option<&'a str>,
        description: Option<&'a str>,
        site_name: Option<&'a str>,
        image: bool,
    }
    let info = r
        .info
        .as_ref()
        .map(|i| [i.width, i.height, i.duration_ms])
        .filter(|fields| fields.iter().any(Option::is_some));
    let canonical = Canonical {
        caption: r.caption.as_deref().filter(|c| !c.is_empty()),
        format: r.format.as_deref(),
        formatted_body: r.formatted_body.as_deref(),
        reply_to: r.reply_to.as_deref(),
        thread_root: r.thread_root.as_deref(),
        info,
        thumbnail: r.thumbnail_upload_id.is_some(),
        previews: r.url_previews.as_ref().map(|previews| {
            previews
                .iter()
                .map(|p| Preview {
                    matched_url: &p.matched_url,
                    title: p.title.as_deref(),
                    description: p.description.as_deref(),
                    site_name: p.site_name.as_deref(),
                    image: p.image_upload_id.is_some(),
                })
                .collect()
        }),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"axon.media_send.v1\0");
    // Serialising plain strings, options and booleans cannot fail.
    hasher.update(serde_json::to_vec(&canonical).unwrap_or_default());
    hasher.finalize().into()
}

/// One request to admit, as the route validated it.
pub(crate) struct Admission {
    pub account_id: Uuid,
    pub room_id: String,
    pub txn_id: String,
    pub retry_of: Option<i32>,
    pub fingerprint: [u8; 32],
    pub request: StoredRequest,
}

/// How an admission answered.
#[derive(Debug)]
pub(crate) enum Admitted {
    /// A new attempt was accepted: `202`.
    Accepted(MediaSendStatus),
    /// The request names a send already accepted: `200` with its status.
    Existing(MediaSendStatus),
}

/// The ports the worker and admission run against.
pub struct MediaSendPorts {
    pub store: Store,
    pub sender: Arc<dyn MessageSender>,
    pub uploads: Arc<dyn StagedUploadService>,
    pub thumbnailer: Option<Arc<dyn crate::SendThumbnailer>>,
    pub live: broadcast::Sender<LiveFrame>,
    /// A queued attempt starts only once its account's sync is `ready`.
    pub sync_state: Arc<dyn SyncStateProvider>,
}

/// Proof that boot recovery ran, which [`MediaSends::start`] requires: no
/// admission or worker may run before abandoned admissions are released and
/// interrupted attempts requeued or settled (ADR 0143 section 2).
#[must_use]
pub struct RecoveredMediaSends(());

/// Boot recovery for asynchronous sends. Run it before anything else touches
/// staged uploads at boot, and before [`MediaSends::start`].
pub async fn recover_media_sends(
    store: &Store,
    uploads: &dyn StagedUploadService,
) -> Result<RecoveredMediaSends, StoreError> {
    let recovery = store
        .recover_media_sends(QUEUE_WINDOW, RETRY_RETENTION)
        .await?;
    for settled in &recovery.dispatched {
        uploads.remove_consumed_files(&settled.consumed).await;
        let record = &settled.record;
        if record.state == MediaSendState::Sent {
            tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, event_id = record.event_id.as_deref(), "async media send: interrupted after its dispatch marker; sent, by its stored event");
        } else {
            tracing::warn!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, "async media send: interrupted after its dispatch marker; outcome unknown");
        }
    }
    for record in &recovery.reconciled {
        log_reconciled(record);
    }
    for record in &recovery.requeued {
        tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, "async media send: interrupted before dispatch; queued again");
    }
    if recovery.abandoned > 0 {
        tracing::info!(
            count = recovery.abandoned,
            "async media send: released abandoned admissions"
        );
    }
    log_logout(&recovery.logged_out);
    Ok(RecoveredMediaSends(()))
}

/// Asynchronous media sends: admission, the queue and its workers.
pub struct MediaSends {
    store: Store,
    sender: Arc<dyn MessageSender>,
    uploads: Arc<dyn StagedUploadService>,
    thumbnailer: Option<Arc<dyn crate::SendThumbnailer>>,
    live: broadcast::Sender<LiveFrame>,
    sync_state: Arc<dyn SyncStateProvider>,
    slots: Arc<Slots>,
    queue: Mutex<Queue>,
    /// Woken when work is queued or a worker frees up.
    wake: Notify,
    /// Admissions in progress, by send. The sender is never written: a
    /// replay waits for it to drop.
    admissions: Mutex<HashMap<Uuid, watch::Receiver<()>>>,
    /// Accounts whose logout is stopping their sends: their event requests
    /// are blocked.
    stopping: Mutex<HashSet<Uuid>>,
    /// Woken whenever a running attempt leaves the queue's `running`.
    finished: Notify,
    workers: usize,
}

impl MediaSends {
    /// Start the dispatcher, with `workers` attempts running at once, and the
    /// maintenance pass, after adopting every attempt the store has queued.
    pub async fn start(
        recovered: RecoveredMediaSends,
        ports: MediaSendPorts,
        workers: usize,
    ) -> Result<Arc<Self>, StoreError> {
        let RecoveredMediaSends(()) = recovered;
        let sends = Arc::new(Self {
            store: ports.store,
            sender: ports.sender,
            uploads: ports.uploads,
            thumbnailer: ports.thumbnailer,
            live: ports.live,
            sync_state: ports.sync_state,
            slots: Arc::new(Slots {
                used: Mutex::new(0),
                cap: MAX_ACTIVE_SENDS,
            }),
            queue: Mutex::new(Queue::default()),
            wake: Notify::new(),
            admissions: Mutex::new(HashMap::new()),
            stopping: Mutex::new(HashSet::new()),
            finished: Notify::new(),
            workers: workers.max(1),
        });
        sends.reconcile_queue().await?;
        tokio::spawn(supervise("dispatcher", sends.clone(), |sends| {
            Box::pin(sends.dispatch())
        }));
        tokio::spawn(supervise("maintenance", sends.clone(), |sends| {
            Box::pin(sends.maintain())
        }));
        tracing::info!(
            workers = sends.workers,
            max_active = MAX_ACTIVE_SENDS,
            "async media sends started"
        );
        Ok(sends)
    }

    fn publish(&self, record: &MediaSendRecord) {
        if let Some(status) = record.status() {
            // No subscriber is not an error: clients read the status back.
            let _ = self.live.send(LiveFrame::MediaSendUpdated(status));
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn admissions(&self) -> MutexGuard<'_, HashMap<Uuid, watch::Receiver<()>>> {
        self.admissions.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn stopping(&self) -> MutexGuard<'_, HashSet<Uuid>> {
        self.stopping.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn enqueue(&self, account_id: Uuid, entry: Entry) {
        self.queue().push(account_id, entry);
        self.wake.notify_one();
    }

    // ---- Admission --------------------------------------------------------

    /// Admit a request, or answer for the send its transaction holds. Runs
    /// in a task of its own, which finishes the admission whether or not the
    /// caller is still waiting.
    pub(crate) async fn admit(
        self: &Arc<Self>,
        admission: Admission,
    ) -> Result<Admitted, ApiError> {
        let sends = self.clone();
        tokio::spawn(async move { sends.admit_owned(admission).await })
            .await
            .map_err(|_| ApiError::internal())?
    }

    async fn admit_owned(self: Arc<Self>, admission: Admission) -> Result<Admitted, ApiError> {
        let (account_id, room_id) = (admission.account_id, admission.room_id.as_str());
        let account = self
            .store
            .get_account(account_id)
            .await?
            .ok_or_else(|| ApiError::not_found("account not found"))?;
        if account.state != AccountState::Active {
            return Err(ApiError::forbidden(format!(
                "account {account_id} is not active"
            )));
        }
        let device_id = account
            .device_id
            .ok_or_else(|| ApiError::service_unavailable("account is not signed in"))?;
        let identity = MediaSendIdentity {
            matrix_user_id: account.user_id,
            homeserver_url: account.homeserver_url,
            device_id,
        };
        let upload_ids = admission.request.upload_ids();
        let request = MediaSendAdmissionRequest {
            account_id,
            room_id,
            txn_id: &admission.txn_id,
            identity: &identity,
            fingerprint: &admission.fingerprint,
            retry_of: admission.retry_of,
            upload_ids: &upload_ids,
        };
        let deadline = tokio::time::Instant::now() + JOIN_WAIT;
        loop {
            let slot = self.slots.try_take();
            let answer = match &slot {
                Some(_) => self.store.begin_media_send_admission(&request).await?,
                // Full. A request that only looks a send up needs no slot;
                // anything else waits for one, before claiming any file.
                None => match self.store.lookup_media_send_admission(&request).await? {
                    Some(answer) => answer,
                    None => {
                        tracing::info!(%account_id, room_id, txn_id = %admission.txn_id, max_active = MAX_ACTIVE_SENDS, "async media send refused: admission is full");
                        return Err(ApiError::service_unavailable(
                            "too many media sends are in progress; try again shortly",
                        )
                        .with_retry_after(FULL_RETRY_AFTER_SECS));
                    }
                },
            };
            match answer {
                MediaSendAdmission::Reserved {
                    send_id,
                    attempt,
                    uploads,
                } => {
                    let Some(slot) = slot else {
                        // A lookup never reserves.
                        return Err(ApiError::internal());
                    };
                    return self
                        .validate_and_accept(&admission, &identity, send_id, attempt, uploads, slot)
                        .await;
                }
                MediaSendAdmission::Existing(record) => {
                    let status = record.status().ok_or_else(ApiError::internal)?;
                    tracing::debug!(%account_id, room_id, send_id = %status.send_id, state = status.state.as_str(), "async media send: replay answered with its status");
                    return Ok(Admitted::Existing(status));
                }
                MediaSendAdmission::Reconciled(record) => {
                    log_reconciled(&record);
                    self.publish(&record);
                    let status = record.status().ok_or_else(ApiError::internal)?;
                    return Ok(Admitted::Existing(status));
                }
                MediaSendAdmission::InProgress { send_id } => {
                    drop(slot);
                    self.wait_for_admission(send_id, deadline).await?;
                }
                MediaSendAdmission::Conflict(conflict) => {
                    tracing::info!(%account_id, room_id, txn_id = %admission.txn_id, ?conflict, "async media send refused: conflict");
                    return Err(ApiError::conflict(match conflict {
                        MediaSendConflict::Fingerprint => {
                            "txn_id was already used for a different send in this room"
                        }
                        MediaSendConflict::NoAcceptedAttempt => {
                            "retry_of names an attempt, but this send has no accepted attempt"
                        }
                        MediaSendConflict::StaleRetry => {
                            "retry_of is not this send's current failed attempt"
                        }
                    }));
                }
                MediaSendAdmission::UploadUnavailable(upload_id) => {
                    tracing::info!(%account_id, room_id, %upload_id, "async media send refused: upload not available");
                    return Err(ApiError::not_found("upload not found"));
                }
                MediaSendAdmission::DuplicateUpload(_) => {
                    return Err(ApiError::bad_request(
                        "upload IDs must be distinct within a send",
                    ));
                }
                MediaSendAdmission::Contended => {
                    return Err(ApiError::service_unavailable(
                        "this txn_id is busy; try again shortly",
                    )
                    .with_retry_after(1));
                }
            }
        }
    }

    /// Wait for the admission of `send_id` to end, so the caller can ask the
    /// store again.
    async fn wait_for_admission(
        &self,
        send_id: Uuid,
        deadline: tokio::time::Instant,
    ) -> Result<(), ApiError> {
        let busy = || {
            ApiError::service_unavailable("the earlier request with this txn_id is still running")
                .with_retry_after(FULL_RETRY_AFTER_SECS)
        };
        let running = self.admissions().get(&send_id).cloned();
        match running {
            Some(mut running) => {
                // Never written: `Err` is the admission's guard dropping.
                let _ = tokio::time::timeout_at(deadline, running.changed())
                    .await
                    .map_err(|_| busy())?;
            }
            // Between its reservation and its registration, or just ended.
            None => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(busy());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        Ok(())
    }

    async fn validate_and_accept(
        &self,
        admission: &Admission,
        identity: &MediaSendIdentity,
        send_id: Uuid,
        attempt: i32,
        uploads: Vec<MediaUpload>,
        slot: Slot,
    ) -> Result<Admitted, ApiError> {
        let (account_id, room_id) = (admission.account_id, admission.room_id.as_str());
        let started = Instant::now();
        let _registered = AdmissionRegistration::new(self, send_id);
        let reservation = Reservation {
            store: self.store.clone(),
            send_id,
            attempt,
            armed: true,
        };
        let checked = tokio::time::timeout(
            ADMISSION_BACKSTOP,
            self.check_claims(&admission.request, &uploads),
        )
        .await
        .unwrap_or_else(|_| {
            Err(
                ApiError::service_unavailable("checking the uploads took too long; try again")
                    .with_retry_after(FULL_RETRY_AFTER_SECS),
            )
        });
        let thumbnail = match checked {
            Ok(thumbnail) => thumbnail,
            Err(error) => {
                let (status, error_code) = error.diagnostics();
                tracing::info!(%account_id, room_id, %send_id, attempt, status, error_code, elapsed_ms = started.elapsed().as_millis(), "async media send refused at admission; claims released");
                reservation.abandon().await;
                return Err(error);
            }
        };
        let request = serde_json::to_value(&admission.request).map_err(|_| ApiError::internal())?;
        let accepted = self
            .store
            .accept_media_send(&MediaSendAcceptance {
                send_id,
                attempt,
                identity,
                request: &request,
                thumbnail: thumbnail.as_ref(),
                queue_window: QUEUE_WINDOW,
            })
            .await;
        let record = match accepted {
            Ok(Some(record)) => record,
            Ok(None) => {
                // Reconciliation calls off a retry whose rejected attempt
                // turns out to be in the room, releasing its claims (ADR 0143
                // section 2). Boot recovery is the only other release, and it
                // runs before admission opens.
                let current = self
                    .store
                    .get_media_send(account_id, room_id, send_id)
                    .await?;
                if let Some(status) = current
                    .as_ref()
                    .filter(|record| record.state == MediaSendState::Sent)
                    .and_then(|record| record.status())
                {
                    reservation.disarm();
                    tracing::info!(%account_id, room_id, %send_id, attempt, event_id = status.event_id.as_deref(), "async media send: retry called off; the attempt it retried was sent");
                    return Ok(Admitted::Existing(status));
                }
                // Or the account's logout began after admission checked it,
                // perhaps followed by a login on a new device: nothing is
                // accepted under the old session, and the claims go back.
                reservation.abandon().await;
                let account = self.store.get_account(account_id).await?;
                match account {
                    Some(account) if account.state != AccountState::Active => {
                        tracing::info!(%account_id, room_id, %send_id, attempt, "async media send refused: the account logged out during admission; claims released");
                        return Err(ApiError::forbidden(format!(
                            "account {account_id} is not active"
                        )));
                    }
                    Some(account)
                        if account.device_id.as_deref() != Some(identity.device_id.as_str()) =>
                    {
                        // The same request admitted again runs under the new
                        // session.
                        tracing::info!(%account_id, room_id, %send_id, attempt, "async media send refused: the account signed in again during admission; claims released");
                        return Err(ApiError::service_unavailable(
                            "the account's session changed while the send was admitted; try again",
                        )
                        .with_retry_after(1));
                    }
                    _ => {}
                }
                tracing::error!(%account_id, room_id, %send_id, attempt, "async media send: the reservation vanished before acceptance");
                return Err(ApiError::internal());
            }
            Err(error) => {
                reservation.abandon().await;
                return Err(error.into());
            }
        };
        reservation.disarm();
        tracing::info!(%account_id, room_id, %send_id, attempt, uploads = uploads.len(), thumbnail = thumbnail.is_some(), elapsed_ms = started.elapsed().as_millis(), "async media send accepted");
        self.publish(&record);
        let status = record.status().ok_or_else(ApiError::internal)?;
        self.enqueue(
            account_id,
            Entry {
                send_id,
                attempt,
                slot,
                queued_at: Instant::now(),
            },
        );
        Ok(Admitted::Accepted(status))
    }

    /// Check the uploads the store claimed, in the order the request named
    /// them, as the synchronous send checks the ones it claims (ADR 0142
    /// section 4). Returns the client thumbnail, normalised, when it was
    /// ready within its budget.
    async fn check_claims(
        &self,
        request: &StoredRequest,
        uploads: &[MediaUpload],
    ) -> Result<Option<MediaSendThumbnail>, ApiError> {
        let mut rows = uploads.iter();
        let original = rows.next().ok_or_else(ApiError::internal)?;
        check_kind(send_kind(original.kind.into()), &request.fields())?;
        self.uploads.check_claimed_file(original).await?;
        let mut thumbnail = None;
        if request.thumbnail_upload_id.is_some() {
            let row = rows.next().ok_or_else(ApiError::internal)?;
            match self
                .uploads
                .check_claimed_thumbnail(row, CLIENT_THUMBNAIL_BUDGET)
                .await?
            {
                SendThumbnail::Ready(t) => {
                    thumbnail = Some(MediaSendThumbnail {
                        bytes: t.bytes,
                        mimetype: t.mimetype,
                        width: t.width,
                        height: t.height,
                    });
                }
                SendThumbnail::Skipped(error_kind) => {
                    tracing::warn!(account_id = %row.account_id, upload_id = %row.upload_id, error_kind, "client thumbnail not ready within its budget; sending without it");
                }
            }
        }
        for row in rows {
            self.uploads.check_claimed_preview(row).await?;
        }
        Ok(thumbnail)
    }

    // ---- The queue and its workers ----------------------------------------

    /// Hand queued attempts to at most `workers` running at once, in turn
    /// across accounts.
    async fn dispatch(self: Arc<Self>) {
        let workers = Arc::new(tokio::sync::Semaphore::new(self.workers));
        loop {
            let Ok(permit) = workers.clone().acquire_owned().await else {
                return;
            };
            let (account_id, entry) = loop {
                let next = {
                    let ready =
                        |account_id: Uuid| self.sync_state.sync_state(account_id) == "ready";
                    self.queue().pop_next(ready)
                };
                if let Some(next) = next {
                    break next;
                }
                // Work is waiting on an account that is not ready: look again
                // shortly, or sooner if something is queued.
                if self.queue().is_empty() {
                    self.wake.notified().await;
                } else {
                    let _ = tokio::time::timeout(NOT_READY_POLL, self.wake.notified()).await;
                }
            };
            let cancel = self
                .queue()
                .running
                .get(&entry.key())
                .map(|running| running.cancel.clone())
                .unwrap_or_default();
            let sends = self.clone();
            tokio::spawn(async move {
                let (send_id, attempt) = (entry.send_id, entry.attempt);
                let run = tokio::spawn({
                    let sends = sends.clone();
                    async move { sends.run(account_id, entry, permit, cancel).await }
                });
                let still_queued = match run.await {
                    Ok(entry) => entry,
                    Err(_) => {
                        // A panic outside the attempt's own task, as while
                        // rebuilding it: settle it here rather than leave it
                        // running until the next boot. Its slot and worker
                        // went with the panic, and it counts until settled.
                        let _slot = sends.slots.take();
                        if let Some(settled) =
                            sends.settle(send_id, attempt, Ended::Panicked, None).await
                        {
                            sends.uploads.remove_consumed_files(&settled.consumed).await;
                            sends.publish(&settled.record);
                        }
                        None
                    }
                };
                {
                    let mut queue = sends.queue();
                    queue.running.remove(&(send_id, attempt));
                    if let Some(entry) = still_queued {
                        queue.push(account_id, entry);
                    }
                }
                sends.finished.notify_waiters();
                sends.wake.notify_one();
            });
        }
    }

    /// Run one queued attempt to settlement. Returns the entry, with its slot,
    /// if the attempt could not be started and may still be queued. `worker`
    /// is this attempt's place among the workers. `cancel` is a logout's
    /// stop ([`stop_account`](Self::stop_account)).
    async fn run(
        self: &Arc<Self>,
        account_id: Uuid,
        entry: Entry,
        worker: OwnedSemaphorePermit,
        cancel: CancellationToken,
    ) -> Option<Entry> {
        let (send_id, attempt) = (entry.send_id, entry.attempt);
        let started = match self.store.start_media_send(send_id, attempt).await {
            // Already settled, or past its queue deadline. Then the row is
            // still queued and counts toward the cap, so settle it before
            // its slot is released.
            Ok(None) => self.expire().await.map(|()| None),
            started => started,
        };
        let job = match started {
            Ok(Some(job)) => job,
            Ok(None) => return None,
            Err(error) => {
                tracing::warn!(%account_id, %send_id, attempt, error = %error, "async media send: could not start; trying again shortly");
                tokio::time::sleep(START_BACKOFF).await;
                return Some(entry);
            }
        };
        let slot = entry.slot;
        let room_id = job.record.room_id.clone();
        self.publish(&job.record);
        tracing::info!(%account_id, %room_id, %send_id, attempt, "async media send started");
        let started = Instant::now();

        // The attempt runs in a task of its own, so a panic in it still
        // settles the job here. The original's readers are waited for before
        // its claim is settled.
        let mut lease = FileLease::default();
        let mut attempt_task = {
            let sends = self.clone();
            let built = self.build(&job, &mut lease).await;
            tokio::spawn(async move {
                let (request, media, previews) = match built {
                    Ok(built) => built,
                    Err(failure) => return MediaAttemptOutcome::Failed(failure),
                };
                let identity = &job.record.identity;
                let ledger: Arc<dyn MediaSendLedger> = Arc::new(StoreLedger {
                    sends: sends.clone(),
                    account_id,
                    send_id,
                    attempt,
                });
                let attempt = MediaAttempt {
                    send_id,
                    attempt,
                    user_id: &identity.matrix_user_id,
                    device_id: &identity.device_id,
                    caption: request.caption.as_deref().unwrap_or_default(),
                    formatted: request.formatted(),
                    relation: request.relation(),
                    previews,
                    media,
                };
                sends
                    .sender
                    .send_media_attempt(account_id, &job.record.room_id, attempt, ledger)
                    .await
            })
        };
        // A logout's stop cancels the attempt wherever it is. The event
        // request may be in flight: past the marker, that is an unknown
        // outcome like any other.
        let joined = tokio::select! {
            biased;
            joined = &mut attempt_task => joined,
            () = cancel.cancelled() => {
                attempt_task.abort();
                (&mut attempt_task).await
            }
        };
        let outcome = joined.as_ref().ok().cloned();
        let ended = match &joined {
            Ok(outcome) => Ended::Outcome(outcome),
            Err(error) if error.is_cancelled() => {
                tracing::info!(%account_id, %room_id, %send_id, attempt, "async media send: stopped by the account's logout");
                Ended::Stopped
            }
            Err(_) => Ended::Panicked,
        };
        lease.released(account_id).await;
        let settled = self.settle(send_id, attempt, ended, Some(worker)).await;
        let Some(settled) = settled else {
            // An earlier try committed but its answer was lost, or the
            // account is gone. Startup cleanup removes any consumed files.
            tracing::warn!(%account_id, %room_id, %send_id, attempt, "async media send: already settled, or deleted");
            if let Ok(Some(record)) = self
                .store
                .get_media_send(account_id, &room_id, send_id)
                .await
            {
                self.publish(&record);
            }
            return None;
        };
        self.uploads.remove_consumed_files(&settled.consumed).await;
        self.publish(&settled.record);
        let record = &settled.record;
        if record.state == MediaSendState::Sent
            && !matches!(outcome, Some(MediaAttemptOutcome::Sent { .. }))
        {
            tracing::info!(%account_id, %room_id, %send_id, attempt, event_id = record.event_id.as_deref(), "async media send: the attempt's own outcome was not sent, but its event is stored");
        }
        tracing::info!(
            %account_id,
            %room_id,
            %send_id,
            attempt,
            state = record.state.as_str(),
            event_id = record.event_id.as_deref(),
            error_code = record.error_code.as_deref(),
            retry_allowed = record.retry_allowed,
            consumed = settled.consumed.len(),
            released = settled.released.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "async media send settled"
        );
        drop(slot);
        None
    }

    /// Rebuild an attempt's request, original, thumbnail and previews from
    /// its job. A failure here is before any upload, so it is definite.
    async fn build(
        &self,
        job: &MediaSendJob,
        lease: &mut FileLease,
    ) -> Result<
        (
            StoredRequest,
            axon_core::MediaSend,
            Option<Vec<LinkPreview>>,
        ),
        MediaAttemptFailure,
    > {
        let record = &job.record;
        let (account_id, send_id) = (record.account_id, record.send_id);
        let internal = |what: &'static str| {
            tracing::warn!(%account_id, %send_id, what, "async media send: could not rebuild the attempt");
            MediaAttemptFailure::retryable(code::INTERNAL)
        };
        match self.store.get_account(account_id).await {
            Ok(Some(account)) if account.state == AccountState::Active => {}
            // Logged out: a retry after the next login runs under that
            // session (ADR 0143 section 2).
            Ok(Some(_)) => return Err(MediaAttemptFailure::retryable(code::ACCOUNT_UNAVAILABLE)),
            Ok(None) => return Err(MediaAttemptFailure::permanent(code::ACCOUNT_UNAVAILABLE)),
            Err(_) => return Err(internal("account")),
        }
        let request: StoredRequest =
            serde_json::from_value(job.request.clone()).map_err(|_| internal("request"))?;
        if request.v != REQUEST_VERSION {
            return Err(internal("request_version"));
        }
        let row = |id: Uuid| job.uploads.iter().find(|u| u.upload_id == id);
        let original = row(request.upload_id).ok_or_else(|| internal("original_row"))?;
        let file =
            self.uploads
                .check_claimed_file(original)
                .await
                .map_err(|error| match error {
                    // The account's limit dropped below the file after staging.
                    StageUploadError::TooLarge { .. } => {
                        MediaAttemptFailure::permanent(code::UPLOAD_TOO_LARGE)
                    }
                    _ => internal("original_file"),
                })?;
        let fields = request.fields();
        let mut attachment =
            claimed_attachment(file, lease, &fields).map_err(|_| internal("original_kind"))?;
        attachment.thumbnail = job.thumbnail.clone().map(|t| MediaThumbnail {
            bytes: t.bytes,
            mimetype: t.mimetype,
            width: t.width,
            height: t.height,
        });
        let media = inspect_image(
            attachment,
            self.thumbnailer.clone(),
            account_id,
            &record.room_id,
            &fields,
        );
        let previews = match &request.url_previews {
            None => None,
            Some(list) => {
                let mut previews = Vec::with_capacity(list.len());
                for p in list {
                    let image = match p.image_upload_id {
                        None => None,
                        Some(id) => {
                            let row = row(id).ok_or_else(|| internal("preview_row"))?;
                            Some(
                                self.uploads
                                    .check_claimed_preview(row)
                                    .await
                                    .map_err(|_| internal("preview_image"))?,
                            )
                        }
                    };
                    previews.push(LinkPreview {
                        metadata: p.metadata(),
                        image,
                    });
                }
                Some(previews)
            }
        };
        Ok((request, media, previews))
    }

    /// Settle an attempt as it ended, trying until the store answers:
    /// nothing else settles the row before the next boot, and an event id
    /// known only here would be lost by then. The attempt keeps its slot
    /// meanwhile, but gives its worker back at the first failure. Returns
    /// `None` if the attempt is no longer active.
    async fn settle(
        &self,
        send_id: Uuid,
        attempt: i32,
        ended: Ended<'_>,
        mut worker: Option<OwnedSemaphorePermit>,
    ) -> Option<SettledMediaSend> {
        if matches!(ended, Ended::Panicked) {
            tracing::error!(%send_id, attempt, "async media send: the attempt panicked");
        }
        let mut backoff = SETTLE_BACKOFF;
        let mut tried = 0_u32;
        loop {
            let result = match ended {
                Ended::Outcome(outcome) => {
                    let settlement = match outcome {
                        MediaAttemptOutcome::Sent { event_id } => {
                            MediaSendSettlement::Sent { event_id }
                        }
                        MediaAttemptOutcome::Failed(failure) => MediaSendSettlement::Failed {
                            error_code: failure.code,
                            retry_allowed: failure.retry_allowed,
                        },
                        MediaAttemptOutcome::OutcomeUnknown => MediaSendSettlement::OutcomeUnknown,
                    };
                    self.store
                        .settle_media_send(send_id, attempt, settlement, RETRY_RETENTION)
                        .await
                }
                Ended::Panicked => {
                    self.settle_interrupted(send_id, attempt, code::INTERNAL)
                        .await
                }
                Ended::Stopped => {
                    self.settle_interrupted(send_id, attempt, code::ACCOUNT_UNAVAILABLE)
                        .await
                }
            };
            match result {
                Ok(settled) => return settled,
                Err(error) => {
                    tried = tried.saturating_add(1);
                    tracing::warn!(%send_id, attempt, tried, error = %error, retry_in_ms = backoff.as_millis(), "async media send: settling failed; trying again");
                    drop(worker.take());
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(SETTLE_BACKOFF_MAX);
                }
            }
        }
    }

    /// The attempt's task panicked, or a logout stopped it. Its dispatch
    /// marker, if written, means the event request may have gone out;
    /// otherwise nothing was sent, and it fails retryably with `error_code`.
    async fn settle_interrupted(
        &self,
        send_id: Uuid,
        attempt: i32,
        error_code: &'static str,
    ) -> Result<Option<SettledMediaSend>, StoreError> {
        if let Some(settled) = self
            .store
            .settle_media_send(
                send_id,
                attempt,
                MediaSendSettlement::OutcomeUnknown,
                RETRY_RETENTION,
            )
            .await?
        {
            return Ok(Some(settled));
        }
        // No marker: only this task could have written one, and it is gone.
        self.store
            .settle_media_send(
                send_id,
                attempt,
                MediaSendSettlement::Failed {
                    error_code,
                    retry_allowed: true,
                },
                RETRY_RETENTION,
            )
            .await
    }

    // ---- Logout -----------------------------------------------------------

    /// Stop the account's sends at the dispatch boundary for its logout (ADR
    /// 0143 section 2), once its state has left `active`. Admission already
    /// refuses it then, and the store writes no dispatch marker for it.
    ///
    /// Its event requests are blocked, auth resends included, until this
    /// returns. Its queued attempts fail as a retryable `account_unavailable`,
    /// and each running attempt is cancelled and settled: `outcome_unknown`
    /// past its marker, with reconciliation open for the logout's drain, and
    /// otherwise `failed` like a queued one. Returns once they have settled,
    /// or after [`STOP_WAIT`] if the store does not answer; the lifecycle's
    /// settlement after sync stops covers anything left.
    pub async fn stop_account(&self, account_id: Uuid) {
        let _blocked = Stopping::new(self, account_id);
        match self
            .store
            .fail_queued_media_sends_at_logout(Some(account_id), RETRY_RETENTION)
            .await
        {
            Ok(failed) => {
                for settled in failed {
                    let record = &settled.record;
                    self.queue().remove(record.send_id, record.attempt);
                    self.publish(record);
                    tracing::info!(%account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, released = settled.released.len(), "async media send failed: the account logged out before it started");
                }
            }
            Err(error) => {
                tracing::warn!(%account_id, error = %error, "async media send: failing queued sends at logout failed; settling after sync stops will retry");
            }
        }
        let deadline = tokio::time::Instant::now() + STOP_WAIT;
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            let running: Vec<CancellationToken> = self
                .queue()
                .running
                .values()
                .filter(|running| running.account_id == account_id)
                .map(|running| running.cancel.clone())
                .collect();
            if running.is_empty() {
                return;
            }
            for cancel in &running {
                cancel.cancel();
            }
            if tokio::time::timeout_at(deadline, finished).await.is_err() {
                tracing::warn!(%account_id, running = running.len(), wait_secs = STOP_WAIT.as_secs(), "async media send: attempts still settling at logout; settling after sync stops covers them");
                return;
            }
        }
    }

    // ---- Maintenance ------------------------------------------------------

    async fn maintain(self: Arc<Self>) {
        let mut tick = tokio::time::interval(MAINTENANCE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            tick.tick().await;
            if let Err(error) = self.expire().await {
                tracing::warn!(error = %error, "async media send: expiring queued sends failed");
            }
            if let Err(error) = self.reconcile_queue().await {
                tracing::warn!(error = %error, "async media send: reconciling the queue failed");
            }
            if let Err(error) = self.reconcile_from_events().await {
                tracing::warn!(error = %error, "async media send: looking for the events of open sends failed");
            }
        }
    }

    /// Settle as `sent` each open send (`outcome_unknown`, or `failed` after
    /// its marker) whose event is stored: the backstop for evidence that
    /// sync ingest stored but could not record.
    async fn reconcile_from_events(&self) -> Result<(), StoreError> {
        for record in self.store.reconcile_media_sends_from_events(None).await? {
            log_reconciled(&record);
            self.publish(&record);
        }
        Ok(())
    }

    /// Fail every queued attempt past its queue deadline (ADR 0143 section
    /// 5), releasing its uploads for a retry.
    async fn expire(&self) -> Result<(), StoreError> {
        for settled in self
            .store
            .expire_queued_media_sends(RETRY_RETENTION)
            .await?
        {
            let record = &settled.record;
            self.queue().remove(record.send_id, record.attempt);
            self.publish(record);
            tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, released = settled.released.len(), "async media send failed: no worker within the queue window");
        }
        Ok(())
    }

    /// Make the in-memory queue match the store's `queued` rows: adopt any it
    /// lacks, as after boot, and drop any the store no
    /// longer queues, as when an account is deleted.
    async fn reconcile_queue(&self) -> Result<(), StoreError> {
        let listed_at = Instant::now();
        let queued = self.store.list_queued_media_sends().await?;
        let mut adopted = 0_usize;
        {
            let mut queue = self.queue();
            let in_store: HashSet<(Uuid, i32)> =
                queued.iter().map(|q| (q.send_id, q.attempt)).collect();
            queue.retain(|entry| entry.queued_at > listed_at || in_store.contains(&entry.key()));
            for q in queued {
                if queue.contains((q.send_id, q.attempt)) {
                    continue;
                }
                queue.push(
                    q.account_id,
                    Entry {
                        send_id: q.send_id,
                        attempt: q.attempt,
                        slot: self.slots.take(),
                        queued_at: Instant::now(),
                    },
                );
                adopted += 1;
            }
        }
        if adopted > 0 {
            tracing::info!(count = adopted, "async media send: queued sends adopted");
            self.wake.notify_one();
        }
        Ok(())
    }
}

/// Log what settling an account's sends at logout did, at boot.
fn log_logout(logout: &MediaSendLogout) {
    for settled in &logout.failed {
        let record = &settled.record;
        tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, "async media send failed: its account is logged out");
    }
    for settled in &logout.interrupted {
        let record = &settled.record;
        tracing::warn!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, state = record.state.as_str(), "async media send: still sending after its marker when its account logged out");
    }
    for record in &logout.reconciled {
        log_reconciled(record);
    }
    for record in &logout.closed {
        tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, state = record.state.as_str(), "async media send: reconciliation closed; its account is logged out");
    }
}

fn log_reconciled(record: &MediaSendRecord) {
    tracing::info!(account_id = %record.account_id, room_id = %record.room_id, send_id = %record.send_id, attempt = record.attempt, event_id = record.event_id.as_deref(), "async media send: reconciled from its stored event");
}

/// Run a long-lived task, starting it again if it panics.
async fn supervise<F>(name: &'static str, sends: Arc<MediaSends>, task: F)
where
    F: Fn(Arc<MediaSends>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + 'static,
{
    loop {
        match tokio::spawn(task(sends.clone())).await {
            Err(error) if error.is_panic() => {
                tracing::error!(task = name, "async media send task panicked; restarting");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            _ => return,
        }
    }
}

/// The ledger an attempt reports to: the job's durable record.
struct StoreLedger {
    sends: Arc<MediaSends>,
    account_id: Uuid,
    send_id: Uuid,
    attempt: i32,
}

impl std::fmt::Debug for StoreLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreLedger")
            .field("send_id", &self.send_id)
            .field("attempt", &self.attempt)
            .finish()
    }
}

impl MediaSendLedger for StoreLedger {
    fn uploaded(&self) -> LedgerFuture<'_> {
        Box::pin(async move {
            match self
                .sends
                .store
                .media_send_uploaded(self.send_id, self.attempt)
                .await
            {
                Ok(Some(record)) => {
                    self.sends.publish(&record);
                    Ok(())
                }
                Ok(None) => Err(LedgerError {
                    kind: "not_uploading",
                }),
                Err(_) => Err(LedgerError { kind: "store" }),
            }
        })
    }

    fn mark_dispatched(&self) -> LedgerFuture<'_> {
        Box::pin(async move {
            match self
                .sends
                .store
                .mark_media_send_dispatched(self.send_id, self.attempt)
                .await
            {
                Ok(MediaSendMarker::Written) => Ok(()),
                Ok(MediaSendMarker::SessionEnded) => Err(LedgerError::SESSION_ENDED),
                Ok(MediaSendMarker::NotSending) => Err(LedgerError {
                    kind: "not_sending",
                }),
                Err(_) => Err(LedgerError { kind: "store" }),
            }
        })
    }

    fn event_requests_blocked(&self) -> bool {
        self.sends.stopping().contains(&self.account_id)
    }
}

impl MediaSendsAtLogout for MediaSends {
    fn stop_account(
        &self,
        account_id: Uuid,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(MediaSends::stop_account(self, account_id))
    }
}

/// How a running attempt ended.
enum Ended<'a> {
    Outcome(&'a MediaAttemptOutcome),
    /// Its task panicked.
    Panicked,
    /// A logout cancelled it.
    Stopped,
}

/// An account in [`MediaSends::stop_account`], blocking its event requests
/// until dropped.
struct Stopping<'a> {
    sends: &'a MediaSends,
    account_id: Uuid,
}

impl<'a> Stopping<'a> {
    fn new(sends: &'a MediaSends, account_id: Uuid) -> Self {
        sends.stopping().insert(account_id);
        Self { sends, account_id }
    }
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        self.sends.stopping().remove(&self.account_id);
    }
}

/// An admission's provisional attempt. Abandoned on every path that does not
/// accept it, and from a task of its own if dropped armed, as on a panic.
struct Reservation {
    store: Store,
    send_id: Uuid,
    attempt: i32,
    armed: bool,
}

impl Reservation {
    async fn abandon(mut self) {
        self.armed = false;
        abandon(&self.store, self.send_id, self.attempt).await;
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (store, send_id, attempt) = (self.store.clone(), self.send_id, self.attempt);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { abandon(&store, send_id, attempt).await });
        }
    }
}

async fn abandon(store: &Store, send_id: Uuid, attempt: i32) {
    if let Err(error) = store.abandon_media_send_admission(send_id, attempt).await {
        tracing::warn!(%send_id, attempt, error = %error, "async media send: releasing an admission failed; boot recovery will");
    }
}

/// Registers an admission in progress for replays to wait on, until dropped.
struct AdmissionRegistration<'a> {
    sends: &'a MediaSends,
    send_id: Uuid,
    _running: watch::Sender<()>,
}

impl<'a> AdmissionRegistration<'a> {
    fn new(sends: &'a MediaSends, send_id: Uuid) -> Self {
        let (running, rx) = watch::channel(());
        sends.admissions().insert(send_id, rx);
        Self {
            sends,
            send_id,
            _running: running,
        }
    }
}

impl Drop for AdmissionRegistration<'_> {
    fn drop(&mut self) {
        self.sends.admissions().remove(&self.send_id);
    }
}

/// The global count of sends admitted, queued or running.
struct Slots {
    used: Mutex<usize>,
    cap: usize,
}

impl Slots {
    fn used(&self) -> MutexGuard<'_, usize> {
        self.used.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A slot, if one is free.
    fn try_take(self: &Arc<Self>) -> Option<Slot> {
        let mut used = self.used();
        (*used < self.cap).then(|| {
            *used += 1;
            Slot(self.clone())
        })
    }

    /// A slot for an attempt the store already accepted, even past the cap:
    /// it counts, so admission stays shut until enough of them finish.
    fn take(self: &Arc<Self>) -> Slot {
        *self.used() += 1;
        Slot(self.clone())
    }
}

/// One of [`MAX_ACTIVE_SENDS`], given back when dropped.
struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut used = self.0.used();
        *used = used.saturating_sub(1);
    }
}

/// A queued attempt and its slot.
struct Entry {
    send_id: Uuid,
    attempt: i32,
    slot: Slot,
    queued_at: Instant,
}

impl Entry {
    fn key(&self) -> (Uuid, i32) {
        (self.send_id, self.attempt)
    }
}

/// Queued attempts by account, handed out in turn across accounts.
#[derive(Default)]
struct Queue {
    accounts: HashMap<Uuid, VecDeque<Entry>>,
    /// Accounts with queued work, in the order they are served next.
    turns: VecDeque<Uuid>,
    /// Attempts a worker is running, by send and attempt: a send's retry can
    /// be queued before the attempt it follows has left here.
    running: HashMap<(Uuid, i32), Running>,
}

/// A running attempt's account, and the token that stops it.
struct Running {
    account_id: Uuid,
    cancel: CancellationToken,
}

impl Queue {
    /// Queue an attempt. One that is already queued or running is dropped
    /// with its slot: reconciling can adopt an accepted attempt just before
    /// its admission queues it.
    fn push(&mut self, account_id: Uuid, entry: Entry) {
        if self.contains(entry.key()) {
            return;
        }
        let entries = self.accounts.entry(account_id).or_default();
        if entries.is_empty() {
            self.turns.push_back(account_id);
        }
        entries.push_back(entry);
    }

    /// The next attempt of the first account in turn that is `ready`, now
    /// running. That account goes to the back of the line.
    fn pop_next(&mut self, ready: impl Fn(Uuid) -> bool) -> Option<(Uuid, Entry)> {
        let position = self.turns.iter().position(|account| ready(*account))?;
        let account_id = self.turns.remove(position)?;
        let entries = self.accounts.get_mut(&account_id)?;
        let entry = entries.pop_front()?;
        if entries.is_empty() {
            self.accounts.remove(&account_id);
        } else {
            self.turns.push_back(account_id);
        }
        self.running.insert(
            entry.key(),
            Running {
                account_id,
                cancel: CancellationToken::new(),
            },
        );
        Some((account_id, entry))
    }

    fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    fn contains(&self, key: (Uuid, i32)) -> bool {
        self.running.contains_key(&key)
            || self
                .accounts
                .values()
                .flatten()
                .any(|entry| entry.key() == key)
    }

    fn remove(&mut self, send_id: Uuid, attempt: i32) {
        self.retain(|entry| entry.key() != (send_id, attempt));
    }

    fn retain(&mut self, keep: impl Fn(&Entry) -> bool) {
        self.accounts.retain(|_, entries| {
            entries.retain(&keep);
            !entries.is_empty()
        });
        let accounts = &self.accounts;
        self.turns.retain(|account| accounts.contains_key(account));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(cap: usize) -> Arc<Slots> {
        Arc::new(Slots {
            used: Mutex::new(0),
            cap,
        })
    }

    fn entry(slots: &Arc<Slots>) -> Entry {
        Entry {
            send_id: Uuid::new_v4(),
            attempt: 1,
            slot: slots.take(),
            queued_at: Instant::now(),
        }
    }

    #[test]
    fn slots_cap_admission_and_come_back_when_dropped() {
        let slots = slots(2);
        let a = slots.try_take().expect("first");
        let _b = slots.try_take().expect("second");
        assert!(slots.try_take().is_none(), "full");
        // An accepted attempt adopted at boot counts past the cap.
        let forced = slots.take();
        drop(a);
        assert!(
            slots.try_take().is_none(),
            "still full with the adopted one"
        );
        drop(forced);
        assert!(slots.try_take().is_some());
    }

    /// ADR 0143 section 5: queued work is served in turn across accounts, and
    /// an account that is not ready waits without holding the others up.
    #[test]
    fn the_queue_takes_turns_across_ready_accounts() {
        let slots = slots(16);
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut queue = Queue::default();
        let mut ids = HashMap::new();
        for (account, n) in [(a, 3), (b, 1), (c, 2)] {
            for _ in 0..n {
                let e = entry(&slots);
                ids.entry(account).or_insert_with(Vec::new).push(e.send_id);
                queue.push(account, e);
            }
        }
        let mut order = Vec::new();
        while let Some((account, e)) = queue.pop_next(|account| account != c) {
            order.push((account, e.send_id));
        }
        assert_eq!(
            order,
            [
                (a, ids[&a][0]),
                (b, ids[&b][0]),
                (a, ids[&a][1]),
                (a, ids[&a][2]),
            ]
        );
        assert!(
            !queue.is_empty(),
            "the account that is not ready keeps its work"
        );
        let rest: Vec<_> = std::iter::from_fn(|| queue.pop_next(|_| true))
            .map(|(account, e)| (account, e.send_id))
            .collect();
        assert_eq!(rest, [(c, ids[&c][0]), (c, ids[&c][1])]);
        assert!(queue.is_empty());
        assert_eq!(*slots.used(), 0, "each popped entry gave its slot back");
    }

    #[test]
    fn removing_an_entry_frees_its_slot_and_its_account_turn() {
        let slots = slots(16);
        let account = Uuid::new_v4();
        let mut queue = Queue::default();
        let e = entry(&slots);
        let send_id = e.send_id;
        queue.push(account, e);
        assert!(queue.contains((send_id, 1)));
        queue.remove(send_id, 1);
        assert!(!queue.contains((send_id, 1)));
        assert!(queue.is_empty());
        assert_eq!(*slots.used(), 0);
    }

    /// Reconciling can adopt an accepted attempt before its admission queues
    /// it, so the second entry is dropped with its slot, whether the first is
    /// still queued or already running. The send's next attempt is another.
    #[test]
    fn an_attempt_is_queued_once_and_its_retry_is_not_mistaken_for_it() {
        let slots = slots(16);
        let account = Uuid::new_v4();
        let mut queue = Queue::default();
        let send_id = Uuid::new_v4();
        let of = |attempt| Entry {
            send_id,
            attempt,
            ..entry(&slots)
        };
        queue.push(account, of(1));
        queue.push(account, of(1));
        assert_eq!(*slots.used(), 1, "the duplicate gave its slot back");
        let (_, first) = queue.pop_next(|_| true).expect("queued");
        queue.push(account, of(1));
        assert!(queue.is_empty(), "already running");
        assert_eq!(*slots.used(), 1);

        // Attempt 1 has failed, but its worker has not finished with it.
        queue.push(account, of(2));
        assert!(queue.contains((send_id, 2)));
        queue.remove(send_id, 1);
        let (_, second) = queue.pop_next(|_| true).expect("the retry is queued");
        assert_eq!((first.attempt, second.attempt), (1, 2));
        queue.running.remove(&(send_id, 1));
        assert!(queue.contains((send_id, 2)), "the retry is still running");
    }

    fn request() -> SendMediaRequest {
        serde_json::from_value(serde_json::json!({
            "upload_id": Uuid::new_v4(),
            "caption": "hello",
            "reply_to": "$parent",
            "info": {"width": 4, "height": 3},
            "thumbnail_upload_id": Uuid::new_v4(),
            "url_previews": [{
                "matched_url": "https://example.org",
                "title": "Example",
                "image_upload_id": Uuid::new_v4(),
            }],
            "txn_id": "t1",
        }))
        .unwrap()
    }

    fn with(change: impl FnOnce(&mut serde_json::Value)) -> SendMediaRequest {
        let mut value = serde_json::json!({
            "upload_id": Uuid::new_v4(),
            "caption": "hello",
            "reply_to": "$parent",
            "info": {"width": 4, "height": 3},
            "thumbnail_upload_id": Uuid::new_v4(),
            "url_previews": [{
                "matched_url": "https://example.org",
                "title": "Example",
                "image_upload_id": Uuid::new_v4(),
            }],
            "txn_id": "t2",
        });
        change(&mut value);
        serde_json::from_value(value).unwrap()
    }

    /// ADR 0143 section 2: upload ids and `txn_id` are outside the
    /// fingerprint; every field the event carries is inside it, including
    /// the difference between no previews and `[]`.
    #[test]
    fn the_fingerprint_covers_what_is_sent_and_not_the_upload_ids() {
        let base = fingerprint(&request());
        assert_eq!(fingerprint(&with(|_| {})), base, "fresh upload ids match");
        let differs = |what: &str, change: fn(&mut serde_json::Value)| {
            assert_ne!(fingerprint(&with(change)), base, "{what}");
        };
        differs("caption", |v| v["caption"] = "other".into());
        differs("reply_to", |v| v["reply_to"] = "$other".into());
        differs("thread_root", |v| v["thread_root"] = "$root".into());
        differs("info", |v| v["info"]["width"] = 5.into());
        differs("no thumbnail", |v| {
            v["thumbnail_upload_id"] = serde_json::Value::Null
        });
        differs("preview title", |v| {
            v["url_previews"][0]["title"] = "T".into()
        });
        differs("preview image", |v| {
            v["url_previews"][0]["image_upload_id"] = serde_json::Value::Null
        });
        differs("formatting", |v| {
            v["format"] = "org.matrix.custom.html".into();
            v["formatted_body"] = "<b>hello</b>".into();
        });
        let none = with(|v| {
            v.as_object_mut().unwrap().remove("url_previews");
        });
        let empty = with(|v| v["url_previews"] = serde_json::json!([]));
        assert_ne!(fingerprint(&none), fingerprint(&empty), "omitted is not []");
        // What the send treats as the same is the same.
        let no_caption = with(|v| {
            v.as_object_mut().unwrap().remove("caption");
        });
        let empty_caption = with(|v| v["caption"] = "".into());
        assert_eq!(fingerprint(&no_caption), fingerprint(&empty_caption));
        let no_info = with(|v| {
            v.as_object_mut().unwrap().remove("info");
        });
        let empty_info = with(|v| v["info"] = serde_json::json!({}));
        assert_eq!(fingerprint(&no_info), fingerprint(&empty_info));
    }

    #[test]
    fn the_stored_request_names_its_uploads_in_claim_order_and_round_trips() {
        let r = request();
        let stored = StoredRequest::from(&r);
        assert_eq!(
            stored.upload_ids(),
            [
                r.upload_id,
                r.thumbnail_upload_id.unwrap(),
                r.url_previews.as_ref().unwrap()[0].image_upload_id.unwrap(),
            ]
        );
        let json = serde_json::to_value(&stored).unwrap();
        let back = serde_json::from_value::<StoredRequest>(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }
}
