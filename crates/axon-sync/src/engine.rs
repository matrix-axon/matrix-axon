//! The sync engine: one supervised task per account.
//!
//! [`SyncEngine::start`] spawns a task per active account (accounts come into
//! existence only via the runtime `login`/`import_token` API — there is no
//! boot-time provisioning, ADR 0024). Each task builds a
//! [`Client`], starts a [`SyncService`] (Simplified
//! Sliding Sync, MSC4186), and watches its state. If the service errors or
//! terminates unexpectedly the task restarts it with exponential backoff; a
//! cancellation token drives graceful shutdown.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axon_core::PushMaterial;
use axon_core::{
    AccountDataFrame, EphemeralFrame, InviteAddedFrame, InviteRemovedFrame, LiveEvent, LiveFrame,
    RoomDetailSource, SenderTrustFrame, SyncConfig, SyncStateFrame, UnreadCountsFrame,
};
use axon_media::MediaCacheHandle;
use axon_search::IndexHandle;
use axon_store::{
    Account, AccountAuthKind, AccountDataUpsert, EventCiphertext, EventCrypto, NewEvent,
    PendingUtd, RoomInviteSnapshot, RoomStateRedaction, RoomStateUpsert, RoomUnreadCounts, Store,
    StoreError, TimelineWriteOutcome,
};
use matrix_sdk::config::RequestConfig;
use matrix_sdk::deserialized_responses::EncryptionInfo;
use matrix_sdk::event_handler::{Ctx, RawEvent};
use matrix_sdk::ruma::events::room_key::withheld::ToDeviceRoomKeyWithheldEvent;
use matrix_sdk::ruma::events::{
    AnyGlobalAccountDataEvent, AnyRoomAccountDataEvent, AnySyncEphemeralRoomEvent,
    AnySyncStateEvent, AnySyncTimelineEvent,
};
use matrix_sdk::ruma::push::Action;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId, RoomId};
use matrix_sdk::{Client, Room, RoomState};
use matrix_sdk_ui::room_list_service::{RoomListService, State as RoomListState};
use matrix_sdk_ui::sync_service::{State, SyncService};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::backfill::{self, BackfillHealth, BackfillParams};
use crate::error::{sdk_err, SyncError};
use crate::gateway::SdkGateway;
use crate::homeserver_gate::{outcome_of, Caller, HomeserverGate, HomeserverGates};
use crate::lifecycle::{lock_for, AccountLifecycle, IdentityLocks};
use crate::manager::ClientManager;
use crate::matrix_oauth;
use crate::matrix_oauth_acquire::MatrixOAuthAcquireEngine;
use crate::matrix_oauth_grant::{MatrixOAuthGrantEngine, MatrixOAuthGrantRegistry};
use crate::receipt_settle::HeldRooms;
use crate::redecrypt;
use crate::session_rejection::{self, SessionRejection};
use crate::sync_health::SyncHealth;
use crate::verification::{
    active_flow_rooms, cancel_account_flows, new_registry, on_incoming_request,
    on_incoming_room_request, reap_expired_flows, FlowRegistry, HandledRoomEvents,
    VerificationEngine, VerificationListenerCtx, VerificationRooms,
};

/// Backoff bounds for restarting a failed per-account task.
const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// How often a run may go offline within [`OFFLINE_FLAP_WINDOW`] before it ends.
const OFFLINE_FLAP_LIMIT: usize = 5;
const OFFLINE_FLAP_WINDOW: Duration = Duration::from_secs(10);
/// Outer process-shutdown budget for all tasks on the engine tracker. This is
/// deliberately not the lifecycle per-account reap path: HTTP has already drained,
/// so there are no lifecycle callers waiting on store-dir quiescence, and the
/// tracker also includes non-account tasks such as verification flow drivers.
const ENGINE_TRACKER_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Narrow a matrix-sdk/Matrix-spec `u64` timestamp or count to Postgres's
/// signed `BIGINT`, saturating rather than erroring: a value this large is
/// already meaningless as a timestamp or unread count, and the exact number
/// stops mattering long before this bound. Shared by every u64→i64 boundary
/// in this module so, e.g., a persisted unread count and its live-frame
/// broadcast (see `capture_unread_counts`, which casts this back to `u64`
/// rather than re-deriving from the unclamped source) can't diverge at the
/// boundary.
pub(crate) fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A supervised task's stop handles: the per-account cancellation token plus
/// the task's join handle. Both are needed because cancellation is cooperative —
/// `cancel` only *requests* the stop; the task then drains its sync service and
/// re-decryption queue (still holding open SQLite handles under the account's
/// store dir) before exiting. A lifecycle verb that must know the store dir is
/// quiescent (logout, ahead of a possible re-login restaging it) awaits `handle`.
pub(crate) struct AccountTask {
    pub(crate) cancel: CancellationToken,
    pub(crate) handle: tokio::task::JoinHandle<()>,
    // A failed lifecycle drain may arrange one restart after this task exits.
    stopped: Option<CancellationToken>,
}

impl AccountTask {
    pub(crate) fn spawn(
        tracker: &TaskTracker,
        cancel: CancellationToken,
        run: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        let stopped = CancellationToken::new();
        let notify = stopped.clone().drop_guard();
        let handle = tracker.spawn(async move {
            let _notify = notify;
            run.await;
        });
        Self {
            cancel,
            handle,
            stopped: Some(stopped),
        }
    }

    pub(crate) fn take_stop_signal(&mut self) -> Option<CancellationToken> {
        self.stopped.take()
    }
}

/// `account_id → stop handles` for the per-account supervised tasks.
///
/// Each task runs under a child of the engine-wide cancel token, registered here
/// when it is spawned. The engine-wide token still cascades to every child on
/// [`SyncEngine::shutdown`], but a single account can also be stopped on its own
/// (the logout/delete lifecycle verbs cancel just that account's token and await
/// its handle). Shared (clone of the `Arc`) between the engine and the
/// [`AccountLifecycle`] so both the boot loop and the runtime login verb register
/// onto the same map.
pub(crate) type TaskRegistry = Arc<Mutex<HashMap<Uuid, AccountTask>>>;

/// Owns the per-account sync tasks. Dropping it does not stop the tasks; call
/// [`SyncEngine::shutdown`] to cancel and join them cleanly.
pub struct SyncEngine {
    /// Tracks every supervised task — both the ones spawned at boot and the ones
    /// the lifecycle layer spawns at runtime on a successful login. `shutdown`
    /// closes and waits on it. A [`TaskTracker`] (vs. a `Vec<JoinHandle>`) is what
    /// lets tasks be added after `start` returns.
    tracker: TaskTracker,
    cancel: CancellationToken,
    /// Per-account cancellation handles, so a single account's task can be stopped
    /// without touching the others (the logout/delete verbs). Populated by
    /// [`spawn_supervised`] for both boot-time and runtime-login tasks.
    tasks: TaskRegistry,
    /// Producer end of the live-event bus. The sync tasks publish through clones
    /// of this; [`SyncEngine::live_events`] hands a clone to the API layer so
    /// each WebSocket connection can `subscribe()`.
    live_tx: broadcast::Sender<LiveFrame>,
    /// Per-account client lifecycle. Shared by the supervised sync tasks (which
    /// drive connects + retry) and the message gateway handed to the API layer
    /// (see [`SyncEngine::gateway`]).
    manager: ClientManager,
    /// Store + config handles retained so [`SyncEngine::lifecycle`] can build the
    /// runtime login port with everything a freshly logged-in account's
    /// supervised task needs.
    store: Store,
    config: SyncConfig,
    /// Per-identity lifecycle locks, owned here so every [`AccountLifecycle`] this
    /// engine hands out and every supervised task's verification watcher share the
    /// *same* lock per identity (ADR 0026).
    locks: IdentityLocks,
    /// In-memory registry of interactive SAS verification flows, shared between the
    /// [`VerificationEngine`] (the runtime port) and each account's supervised task
    /// (which listens for peer-initiated requests). Ephemeral — never persisted.
    verifications: FlowRegistry,
    /// Per-account verification room subscriptions (ADR 0040), shared between the
    /// [`VerificationEngine`] (a cross-user `start` adds its DM) and each account's
    /// sync loop (which subscribes the active set). Ephemeral, like `verifications`.
    verification_rooms: VerificationRooms,
    /// Producer handle for the search-index actor (M9), or `None` when search is
    /// disabled. Cloned into every supervised task's persist + re-decryption paths
    /// so newly ingested events are indexed, and into the lifecycle port so a
    /// deleted account's documents are purged.
    index: Option<IndexHandle>,
    /// Handle to the bounded media cache (M11), cloned into the lifecycle port so
    /// account-deletion teardown can purge a deleted account's cached media
    /// (ADR 0024 step 5).
    media: MediaCacheHandle,
    /// Disk-space health of the M10 backfill engine, shared with every account's
    /// backfill task (they write it) and the API status surface (which reads it).
    backfill_health: BackfillHealth,
    /// Per-account sync-service state, shared with every account's supervised
    /// task (they write it, on every state transition) and the API status
    /// surface (which reads it).
    sync_health: SyncHealth,
    /// Pre-account Matrix OAuth QR-login registry and SDK driver (ADR 0097).
    /// Shared by every API accessor; flows are process-ephemeral while their
    /// non-secret crash-recovery breadcrumbs live in Postgres.
    matrix_oauth_acquire: MatrixOAuthAcquireEngine,
    /// Account-scoped Matrix OAuth QR grant registry and SDK driver (ADR 0097).
    matrix_oauth_grant: MatrixOAuthGrantEngine,
    /// Process-wide push router. Held here so the observation channel stays
    /// open when no account is running.
    push: crate::push::PushIngress,
}

impl SyncEngine {
    /// Spawn one supervised sync task per active account in the store. Returns
    /// once tasks are spawned; call [`SyncEngine::shutdown`] to stop them.
    /// Accounts come into existence only through the runtime API (`login` /
    /// `import_token`) — there is no boot-time provisioning, so a `DELETE`
    /// is durable by construction: nothing here can recreate a removed account
    /// (ADR 0024, GH #65/#66).
    pub async fn start(
        store: Store,
        config: SyncConfig,
        index: Option<IndexHandle>,
        media: MediaCacheHandle,
        push_material: PushMaterial,
        push_changed: std::sync::Arc<tokio::sync::Notify>,
    ) -> Result<Self, SyncError> {
        let cancel = CancellationToken::new();
        // The bus exists for the lifetime of the engine regardless of how many
        // accounts there are (zero accounts → an idle but valid `/v1/ws`). The
        // held `_rx` is dropped immediately; `broadcast` keeps the channel open
        // as long as a `Sender` exists, so this does not close it. Capacity is
        // configurable (`sync.live_event_buffer`) — see that field's docs.
        let (live_tx, _rx) = broadcast::channel(config.live_event_buffer);
        // The client manager is the single owner of per-account clients; both the
        // supervised sync tasks and the gateway pull from it.
        let manager = ClientManager::new(store.clone(), config.clone());

        // One tracker holds every task; the runtime login verb spawns onto the
        // same tracker so a logged-in-at-runtime account shuts down with the rest.
        // The task registry is shared the same way, so the lifecycle verbs can
        // cancel a single account's task. Built here (ahead of the spawn loop) so
        // the boot reconcile can drive the runtime delete verb over the same
        // machinery.
        let tracker = TaskTracker::new();
        let tasks: TaskRegistry = Arc::new(Mutex::new(HashMap::new()));
        let push = crate::push::spawn(
            store.clone(),
            push_material,
            push_changed,
            cancel.clone(),
            &tracker,
        );
        // Owned here (not inside `AccountLifecycle`) so the reconcile-time port, the
        // API-time port, and the supervised watchers all share one lock per identity.
        let locks: IdentityLocks = Arc::new(Mutex::new(HashMap::new()));
        let matrix_oauth_grants = MatrixOAuthGrantRegistry::new();
        // Shared by the verification port and every account's incoming-request
        // listener. Ephemeral — lives only as long as the engine.
        let verifications = new_registry();
        // Shared the same way: cross-user verification room subscriptions (ADR 0040).
        let verification_rooms = VerificationRooms::new();
        // Shared disk-space health for the backfill engine (M10): one handle for
        // the whole engine, cloned into each account's backfill task and exposed to
        // the API status surface. Carries the guarded filesystem so `/v1/status`
        // reads free space live.
        let backfill_health = BackfillHealth::new(Some(backfill::guard_path(&config)));
        // Shared per-account sync-service state (see module docs): one handle for
        // the whole engine, written by each account's supervised task and read by
        // the API status surface.
        let sync_health = SyncHealth::new();

        // Crash recovery (ADR 0024), before any account is brought online and
        // before the HTTP listener binds (`axon-server` serves only after `start`
        // returns), so neither sweep races API traffic or a supervised task
        // creating a fresh store dir: finish any interrupted account deletion, then
        // prune row-less store dirs.
        let lifecycle = AccountLifecycle::new(
            store.clone(),
            config.clone(),
            manager.clone(),
            live_tx.clone(),
            cancel.clone(),
            tracker.clone(),
            tasks.clone(),
            locks.clone(),
            verifications.clone(),
            verification_rooms.clone(),
            index.clone(),
            media.clone(),
            backfill_health.clone(),
            sync_health.clone(),
            matrix_oauth_grants.clone(),
            push.clone(),
        );
        crate::reconcile::reconcile_matrix_oauth_acquires(&config, &store).await?;
        crate::reconcile::reconcile_deleting(&lifecycle, &store).await;
        crate::reconcile::prune_orphan_store_dirs(&config, &store).await;
        crate::reconcile::prune_orphan_media_dirs(&media, &store).await;
        let matrix_oauth_acquire = MatrixOAuthAcquireEngine::new(
            store.clone(),
            config.clone(),
            lifecycle.clone(),
            tracker.clone(),
            cancel.clone(),
        );
        let matrix_oauth_grant = MatrixOAuthGrantEngine::new(
            store.clone(),
            config.clone(),
            manager.clone(),
            locks.clone(),
            matrix_oauth_grants.clone(),
            tracker.clone(),
            cancel.clone(),
        );

        // `list_accounts` returns only `active` rows, so a `deactivated` or
        // `deleting` account never gets a supervised task (ADR 0022). Listed after
        // the reconcile so a just-completed deletion is already gone.
        let accounts = store.list_accounts().await?;
        if accounts.is_empty() {
            tracing::warn!("no active accounts; sync engine idle");
        }

        for account in accounts {
            spawn_supervised(
                &tracker,
                &tasks,
                store.clone(),
                config.clone(),
                account,
                cancel.clone(),
                live_tx.clone(),
                manager.clone(),
                locks.clone(),
                verifications.clone(),
                verification_rooms.clone(),
                index.clone(),
                backfill_health.clone(),
                sync_health.clone(),
                matrix_oauth_grants.clone(),
                push.clone(),
            );
        }

        // Durable room cleanup runs on the supervised tracker, with immediate
        // wakeups after a leave and periodic retries after contention or restart.
        let purge_store = store.clone();
        let purge_cancel = cancel.child_token();
        let purge_index = index.clone();
        tracker.spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = purge_cancel.cancelled() => break,
                    _ = ticker.tick() => {},
                    _ = purge_store.room_purge_notified() => {},
                }
                tokio::select! {
                    _ = purge_cancel.cancelled() => break,
                    result = purge_store.retry_room_purges() => {
                        if let Some(index) = &purge_index { index.notify(); }
                        if let Err(error) = result {
                            tracing::warn!(reason = error.diagnostic_reason(), "pending room purges will retry");
                        }
                    }
                }
            }
        });
        // Drop expired remote browse payloads independently of client reads.
        tracker.spawn(crate::acquisition::prune_expired_space_browse(
            store.clone(),
            cancel.child_token(),
        ));
        // Reap terminal verification flows under the same shutdown tracker.
        tracker.spawn(reap_expired_flows(
            verifications.clone(),
            cancel.child_token(),
        ));
        tracker.spawn(matrix_oauth_acquire.clone().reap_loop(cancel.child_token()));
        tracker.spawn(matrix_oauth_grant.clone().reap_loop(cancel.child_token()));

        Ok(SyncEngine {
            tracker,
            cancel,
            tasks,
            live_tx,
            manager,
            store,
            config,
            locks,
            verifications,
            verification_rooms,
            index,
            media,
            backfill_health,
            sync_health,
            matrix_oauth_acquire,
            matrix_oauth_grant,
            push,
        })
    }

    /// A message gateway over the per-account clients, for the API layer's send
    /// path. `axon-server` wraps this in an adapter implementing its
    /// `MessageSender` port; the returned value is cheap to construct and clone.
    pub fn gateway(&self) -> SdkGateway {
        SdkGateway::new(
            self.manager.clone(),
            self.store.clone(),
            self.live_tx.clone(),
        )
    }

    /// Explicit bounded homeserver preview acquisition for API composition.
    pub fn preview_generator(&self) -> Result<crate::HomeserverPreviewGenerator, reqwest::Error> {
        crate::HomeserverPreviewGenerator::new(self.manager.clone())
    }

    /// An authenticated media fetcher over the per-account clients, for the API
    /// layer's `GET /v1/media/{account_id}/…` route. `axon-server` composes this
    /// behind the `axon-media` disk cache and adapts the pair onto its
    /// `MediaProxy` port. `fetch_timeout` bounds each upstream download.
    pub fn media_fetcher(&self, fetch_timeout: std::time::Duration) -> crate::media::SdkMediaProxy {
        crate::media::SdkMediaProxy::new(self.manager.clone(), fetch_timeout)
    }

    /// A producer handle for the live-event bus. The API layer holds this in its
    /// router state and calls [`broadcast::Sender::subscribe`] once per
    /// `/v1/ws` connection. Cloning is cheap and does not affect delivery.
    pub fn live_events(&self) -> broadcast::Sender<LiveFrame> {
        self.live_tx.clone()
    }

    /// The runtime account-lifecycle port (login, …), for the API layer's
    /// lifecycle routes. `axon-server` wraps this in an adapter implementing its
    /// `AccountLifecycle` port; the returned value shares this engine's task
    /// tracker, so an account logged in at runtime is supervised and shut down
    /// alongside the boot-time ones.
    pub fn lifecycle(&self) -> AccountLifecycle {
        AccountLifecycle::new(
            self.store.clone(),
            self.config.clone(),
            self.manager.clone(),
            self.live_tx.clone(),
            self.cancel.clone(),
            self.tracker.clone(),
            self.tasks.clone(),
            self.locks.clone(),
            self.verifications.clone(),
            self.verification_rooms.clone(),
            self.index.clone(),
            self.media.clone(),
            self.backfill_health.clone(),
            self.sync_health.clone(),
            self.matrix_oauth_grant.registry(),
            self.push.clone(),
        )
    }

    /// The pre-account Matrix OAuth QR-login flow engine for `/v1/` acquire
    /// routes. Cloning preserves the single shared registry and global limit.
    pub fn matrix_oauth_acquire(&self) -> MatrixOAuthAcquireEngine {
        self.matrix_oauth_acquire.clone()
    }

    /// The account-scoped Matrix OAuth QR grant engine. Cloning preserves the
    /// shared per-account ownership registry and global flow bounds.
    pub fn matrix_oauth_grant(&self) -> MatrixOAuthGrantEngine {
        self.matrix_oauth_grant.clone()
    }

    /// The backfill engine's disk-space health, for the API status surface
    /// (`GET /v1/status`). Cheap to clone (an `Arc` internally).
    pub fn backfill_health(&self) -> BackfillHealth {
        self.backfill_health.clone()
    }

    /// Every homeserver's load gate (ADR 0122), for the API status surface
    /// (`GET /v1/status`). Cheap to clone (an `Arc` internally).
    pub fn homeserver_gates(&self) -> HomeserverGates {
        self.manager.homeserver_gates()
    }

    /// Each running account's room-detail acquisition queue (ADR 0126), for
    /// the API's room detail reads. Cheap to clone (an `Arc` internally).
    pub fn room_detail_acquisitions(&self) -> crate::acquisition::RoomDetailAcquisitions {
        self.manager.room_detail_acquisitions()
    }

    /// Per-account sync-service state, for the API status surface
    /// (`GET /v1/status`). Cheap to clone (an `Arc` internally).
    pub fn sync_health(&self) -> SyncHealth {
        self.sync_health.clone()
    }

    /// Live megolm-backup snapshot handle (ADR 0098) for `AccountDto.backup`.
    /// Cheap to clone (store + client-manager handles).
    pub fn backup_health(&self) -> crate::backup::BackupHealth {
        crate::backup::BackupHealth::new(self.store.clone(), self.manager.clone())
    }

    /// Each account's homeserver upload limit (ADR 0143 section 6), for the
    /// account reads and upload staging.
    pub fn upload_limits(&self) -> crate::upload_limits::UploadLimits {
        crate::upload_limits::UploadLimits::new(self.manager.clone())
    }

    /// Sign out accounts whose homeserver ends their session (ADR 0154), until
    /// the engine shuts down. Call it once, with the same fully wired port the
    /// API uses, so the sign-out also settles the account's media sends.
    pub fn sign_out_rejected_sessions(&self, lifecycle: AccountLifecycle) {
        self.tracker.spawn(lifecycle.sign_out_rejected_sessions());
    }

    /// The runtime device-verification port, for the API layer's verify routes.
    /// `axon-server` wraps this in an adapter implementing its `VerificationService`
    /// port. Shares this engine's flow registry, task tracker, and cancel token, so
    /// verification driver tasks are supervised and shut down with the engine, and
    /// the flows it tracks are the same ones each account's incoming-request
    /// listener registers.
    pub fn verification(&self) -> VerificationEngine {
        VerificationEngine::new(
            self.store.clone(),
            self.manager.clone(),
            self.verifications.clone(),
            self.live_tx.clone(),
            self.tracker.clone(),
            self.cancel.clone(),
            self.locks.clone(),
            self.verification_rooms.clone(),
        )
    }

    /// The runtime sender-trust port, for the API layer's verification-bundle
    /// route (M7c). `axon-server` wraps this in an adapter implementing its
    /// `SenderTrustService` port. Shares this engine's store and client manager;
    /// it's a read-only port and takes no lifecycle lock (see [`trust`](crate::trust)).
    pub fn sender_trust(&self) -> crate::trust::SenderTrustEngine {
        crate::trust::SenderTrustEngine::new(self.store.clone(), self.manager.clone())
    }

    /// Room-member identity warnings and account-scoped acknowledgement actions.
    pub fn room_identity(&self) -> crate::RoomIdentityEngine {
        crate::RoomIdentityEngine {
            store: self.store.clone(),
            manager: self.manager.clone(),
            locks: self.locks.clone(),
        }
    }

    /// The linked-event reader, for the API layer's Matrix-link card route (ADR
    /// 0138 section 3). Build it once: its clones share the process-wide cap on
    /// card reads in flight. Read-only, no lifecycle lock.
    pub fn linked_events(&self) -> crate::linked_event::LinkedEventReader {
        crate::linked_event::LinkedEventReader::new(
            self.store.clone(),
            self.manager.clone(),
            self.manager.homeserver_gates(),
        )
    }

    /// The runtime device-list port, for the API layer's device-picker route
    /// (M16, ADR 0060). `axon-server` wraps this in an adapter implementing
    /// its `DeviceListService` port. Shares this engine's store and client
    /// manager; read-only, no lifecycle lock (see [`devices`](crate::devices)).
    pub fn devices(&self) -> crate::devices::DeviceListEngine {
        crate::devices::DeviceListEngine::new(self.store.clone(), self.manager.clone())
    }

    /// The runtime cached member-profile port, for best-effort avatar
    /// enrichment on the API's `/members` route. Shares this engine's store and
    /// client manager; read-only, no lifecycle lock (see [`member_profiles`]).
    ///
    /// [`member_profiles`]: crate::member_profiles
    pub fn member_profiles(&self) -> crate::member_profiles::MemberProfileEngine {
        crate::member_profiles::MemberProfileEngine::new(self.store.clone(), self.manager.clone())
    }

    /// Cancel all tracked sync tasks and wait for them to finish. Safe to call
    /// without canceling the token first — this method cancels it internally.
    /// Returns whether every tracked task drained within the shutdown budget.
    pub async fn shutdown(self) -> bool {
        self.cancel.cancel();
        // Close the tracker so `wait` can complete; no new tasks are spawned after
        // shutdown begins (the lifecycle port would spawn onto a closed tracker,
        // which is a no-op-and-error it already guards against).
        self.tracker.close();
        if tokio::time::timeout(ENGINE_TRACKER_DRAIN_TIMEOUT, self.tracker.wait())
            .await
            .is_ok()
        {
            return true;
        }

        tracing::error!(
            timeout_secs = ENGINE_TRACKER_DRAIN_TIMEOUT.as_secs(),
            "sync engine tasks did not finish draining within the timeout; continuing process shutdown"
        );
        false
    }
}

/// Spawn a supervised sync task for `account` onto `tracker`. Shared by boot
/// (one call per active account) and the runtime login verb (one call when a
/// login succeeds), so both paths get identical supervision + shutdown.
///
/// The task runs under a fresh child of the engine-wide `cancel` token; its
/// token + join handle are registered in `tasks` under the account id so a
/// lifecycle verb can stop just this account *and await its drain*. A stale
/// entry for the id should not exist (logout awaits termination before the
/// identity can log back in), but if one does it is cancelled and replaced as a
/// backstop, so an account can never end up with two registered tasks.
// The supervised task genuinely needs every one of these handles; bundling them
// into a context struct would only move the same fields behind one more name.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_supervised(
    tracker: &TaskTracker,
    tasks: &TaskRegistry,
    store: Store,
    config: SyncConfig,
    account: Account,
    cancel: CancellationToken,
    live_tx: broadcast::Sender<LiveFrame>,
    manager: ClientManager,
    locks: IdentityLocks,
    verifications: FlowRegistry,
    verification_rooms: VerificationRooms,
    index: Option<IndexHandle>,
    backfill_health: BackfillHealth,
    sync_health: SyncHealth,
    matrix_oauth_grants: MatrixOAuthGrantRegistry,
    push: crate::push::PushIngress,
) {
    let task_cancel = cancel.child_token();
    let account_id = account.account_id;
    let task = AccountTask::spawn(
        tracker,
        task_cancel.clone(),
        supervise_account(
            store,
            config,
            account,
            task_cancel,
            live_tx,
            manager,
            locks,
            tracker.clone(),
            verifications,
            verification_rooms,
            index,
            backfill_health,
            sync_health,
            matrix_oauth_grants,
            push,
        ),
    );
    if let Some(stale) = tasks
        .lock()
        .expect("task registry poisoned")
        .insert(account_id, task)
    {
        stale.cancel.cancel();
    }
}

/// How long to wait after a failed run that lasted `ran_for`, when `backoff` is
/// next. A run that stayed up for [`BACKOFF_MAX`] worked, so its failure is a
/// new one and starts over.
fn backoff_after(ran_for: Duration, backoff: Duration) -> Duration {
    if ran_for >= BACKOFF_MAX {
        BACKOFF_START
    } else {
        backoff
    }
}

/// Supervise a single account: run it, and on failure restart with exponential
/// backoff until the cancellation token fires.
#[allow(clippy::too_many_arguments)]
async fn supervise_account(
    store: Store,
    config: SyncConfig,
    account: Account,
    cancel: CancellationToken,
    live_tx: broadcast::Sender<LiveFrame>,
    manager: ClientManager,
    locks: IdentityLocks,
    tracker: TaskTracker,
    verifications: FlowRegistry,
    verification_rooms: VerificationRooms,
    index: Option<IndexHandle>,
    backfill_health: BackfillHealth,
    sync_health: SyncHealth,
    matrix_oauth_grants: MatrixOAuthGrantRegistry,
    push: crate::push::PushIngress,
) {
    let mut backoff = BACKOFF_START;

    loop {
        if cancel.is_cancelled() {
            return;
        }

        let started = tokio::time::Instant::now();
        match run_account(
            &store,
            &config,
            &account,
            &cancel,
            &live_tx,
            &manager,
            &locks,
            &tracker,
            &verifications,
            &verification_rooms,
            index.as_ref(),
            &backfill_health,
            &sync_health,
            push.clone(),
        )
        .await
        {
            Ok(()) => {
                // Clean stop (cancellation requested).
                return;
            }
            Err(err) => {
                backoff = backoff_after(started.elapsed(), backoff);
                // Every failed supervised run currently evicts its cached
                // client before retrying. Cancel any secret-bearing grant
                // before waiting for the identity lock its driver holds, then
                // serialize the eviction behind it. Preserving a grant across
                // a transient same-identity restart requires different
                // supervisor semantics and is tracked in #309.
                let identity_lock = lock_for(&locks, &account.user_id, &account.homeserver_url);
                let Some(_identity_guard) = matrix_oauth_grants
                    .cancel_before_identity_lock_or_cancel(
                        account.account_id,
                        identity_lock,
                        &cancel,
                    )
                    .await
                else {
                    return;
                };
                // Drop the cached client so the next attempt reconnects cleanly
                // (a stale session/connection won't be reused across a restart).
                // This awaits the slot lock (see `evict`'s doc), so it can block
                // behind a concurrent `get_or_connect` on this account for as
                // long as that connect takes (unbounded — no connect timeout).
                // Race it against cancellation so a shutdown/logout isn't stalled
                // by a hung homeserver: on cancel, `sever_session` still tears the
                // client down correctly afterward via `take` (which runs only
                // once this task has exited, per `reap_task`), so dropping this
                // eviction attempt loses nothing there; on full process shutdown
                // it doesn't matter either. It only matters for an ordinary
                // restart-after-failure, where `cancel` isn't firing and this
                // always resolves via the eviction itself.
                tokio::select! {
                    () = manager.evict(account.account_id) => {}
                    () = cancel.cancelled() => return,
                }
                if let Some(sync_state) = sync_health.set_error(account.account_id) {
                    let _ = live_tx.send(
                        SyncStateFrame {
                            account_id: account.account_id,
                            sync_state,
                        }
                        .into(),
                    );
                }
                // Signing out cancels this task and waits for it, so another
                // task does it. Until then this one keeps its backoff, and
                // reports again if the sign-out failed.
                if matches!(err, SyncError::SessionRejected) {
                    manager.session_rejections().report(SessionRejection {
                        account_id: account.account_id,
                        run: cancel.clone(),
                    });
                    tracing::info!(
                        account_id = %account.account_id,
                        "stopped syncing an account whose session ended; signing it out"
                    );
                } else {
                    tracing::error!(
                        account_id = %account.account_id,
                        error = %err,
                        backoff_secs = backoff.as_secs(),
                        "account sync task failed; restarting after backoff"
                    );
                }
            }
        }

        // Wait out the backoff, but wake immediately on cancellation.
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Shared context injected into the per-account event handler. Also handed to the
/// backfill task (M10), which persists paged events through the same path.
#[derive(Clone)]
pub(crate) struct PersistContext {
    pub(crate) ingestion: crate::client::IngestionClient,
    pub(crate) store: Store,
    pub(crate) account_id: Uuid,
    /// Producer end of the live-event bus; [`persist_timeline_event`] publishes
    /// each freshly persisted event to it for `/v1/ws` fan-out.
    pub(crate) live_tx: broadcast::Sender<LiveFrame>,
    /// Search-index producer (M9), or `None` when search is disabled. Each
    /// persisted event is enqueued for (re)indexing from the resolved projection.
    pub(crate) index: Option<IndexHandle>,
    /// This account's own Matrix user id, so the room-state handler can recognize
    /// a membership event that is *this user* leaving/being banned (M10 purge).
    pub(crate) local_user_id: Arc<str>,
    /// When set, a leave/ban of the local user destructively purges the room's
    /// stored events + search documents (ADR 0044). Off by default.
    pub(crate) purge_on_leave: bool,
    pub(crate) state_redaction_tx: tokio::sync::mpsc::Sender<OwnedRoomId>,
    /// Coalesces `room_details.changed` frames for metadata state changes
    /// (ADR 0126).
    pub(crate) room_details: crate::room_details::RoomDetailsChanges,
    /// The account run's gap recorder (ADR 0140), drained by
    /// [`persist_timeline_event`] before it stores an event. `None` where no
    /// live sync runs, such as most tests.
    pub(crate) gaps: Option<Arc<crate::backfill::gaps::GapRecorder>>,
}

impl PersistContext {
    pub(crate) fn ingestion_room(
        &self,
        room: &Room,
        event_id: &str,
    ) -> Option<crate::client::AccountClient<Room>> {
        let paired = self
            .ingestion
            .upgrade(self.account_id, room)
            .and_then(|client| client.room(room.room_id()));
        if paired.is_none() {
            tracing::warn!(account_id = %self.account_id, room_id = %room.room_id(), event_id,
                "ingestion room unavailable for decryption retry");
        }
        paired
    }
}

/// A recoverable timeline write failure. Pagers keep their position on
/// either outcome. Permanent value rejections are logged and skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventWriteFailed {
    /// The initial upsert failed, so the event may be missing entirely.
    EventRow,
    /// The re-decryption retry failed for a row the store already holds.
    ExistingUtd,
}

/// What [`persist_event_core`] did with an event it did not fail to write.
#[derive(Debug, Default)]
pub(crate) struct Persisted {
    /// Whether this call inserted the event's row. `false` for an event already
    /// stored, and for one skipped because it can never be stored.
    pub(crate) created: bool,
    /// A backfilled UTD's stored row and the SDK's reason for it, for the
    /// caller to record with the rest of its page.
    pub(crate) utd: Option<(axon_store::PendingUtd, axon_core::UtdReason)>,
    /// Whether this call stored an event that may change a poll's result. Live
    /// sync announces it at once; backfill's caller does so once per page.
    pub(crate) may_affect_poll: bool,
}

/// Parse an event's raw JSON text into a [`serde_json::Value`], logging (with
/// `what` naming the caller's context, e.g. `"state event"`) and returning
/// `None` on failure instead of propagating the parse error. Shared by every
/// handler below that needs generic field access (`type`/`content`/…) a typed
/// `Ev` doesn't expose uniformly — extracted so a fix to this parse/log/skip
/// shape (e.g. a size cap) only needs to land once.
pub(crate) fn parse_raw_json(
    json: &str,
    account_id: Uuid,
    what: &'static str,
) -> Option<serde_json::Value> {
    match serde_json::from_str(json) {
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(account_id = %account_id, what, error = %err, "failed to parse raw event JSON; skipping");
            None
        }
    }
}

/// SDK membership is updated before event dispatch; it remains available after
/// PostgreSQL room metadata is purged. Rejoined rooms accept their new events.
fn skip_departed_room_ingestion(ctx: &PersistContext, room: &Room) -> bool {
    let skip = ctx.purge_on_leave && matches!(room.state(), RoomState::Left | RoomState::Banned);
    if skip {
        tracing::debug!(account_id = %ctx.account_id, room_id = %room.room_id(), "skipping ingestion for purged departed room");
    }
    skip
}

/// Event handler: persist every synced timeline event to Postgres.
///
/// For E2EE rooms, matrix-rust-sdk decrypts the megolm payload before
/// dispatching, so `ev` and `raw` already carry the plaintext content and
/// `enc_info` describes how it was decrypted. UTDs arrive as `m.room.encrypted`
/// events with the ciphertext as content and `enc_info = None`; the
/// re-decryption queue back-fills their `content` once keys arrive.
///
/// Alongside the `events` row this writes the crypto sibling rows (ADR 0015): the
/// ciphertext sibling for UTDs (the only events whose ciphertext the SDK hands
/// us), and the crypto-provenance siblings from `enc_info` for decrypted events.
pub(crate) async fn persist_timeline_event(
    ev: AnySyncTimelineEvent,
    room: Room,
    raw: RawEvent,
    enc_info: Option<EncryptionInfo>,
    push_actions: Vec<Action>,
    Ctx(ctx): Ctx<PersistContext>,
) {
    // Record this response's holes before storing any of its events: the SDK
    // has already broadcast it, and saves its position only after this
    // handler returns, so the rows are durable before a restart could resume
    // past them (ADR 0140).
    if let Some(gaps) = &ctx.gaps {
        let client = room.client();
        gaps.drain(&|| crate::backfill::gaps::joined_room_ids(&client))
            .await;
    }
    // The SDK updates room membership before dispatching a sync batch. Do not
    // retain its departure/trailing events after the state handler captures a purge
    // watermark, even if the worker has already finished deleting room state.
    if skip_departed_room_ingestion(&ctx, &room) {
        crate::media_reconcile::reconcile_unstored(&ctx, room.room_id().as_str(), raw.get()).await;
        return;
    }
    let Some(raw_val) = parse_raw_json(raw.get(), ctx.account_id, "timeline event") else {
        return;
    };
    let redaction_target = (raw_val.get("type").and_then(serde_json::Value::as_str)
        == Some("m.room.redaction"))
    .then(|| crate::meta::redacts(&raw_val).map(str::to_owned))
    .flatten();
    let observed_send =
        crate::media_reconcile::observed_send(&raw_val, ev.sender().as_str(), &ctx.local_user_id);
    let message_receipt =
        crate::media_reconcile::message_receipt(&raw_val, ev.sender().as_str(), &ctx.local_user_id);
    // The live sync path: persist and emit the fresh event to `/v1/ws`. A UTD
    // gets one local decryption retry first (see [`persist_live_event`]), which
    // records its reason, so nothing comes back. This handler passes
    // [`LocalUtdRecheck`]. The unit tests call [`persist_live_event`] with their
    // own counter, so they do not cover this call (#949, #1220).
    let recheck = LocalUtdRecheck {
        room: &room,
        ctx: &ctx,
    };
    // The SDK hands a handler no actions both for an event that matched no rule
    // and for one it could not evaluate. Neither raises the unread count, so
    // `false` is right for both.
    let ingest = Ingest {
        notifies: crate::push::notifies(&push_actions),
        ..ingest_from(&ctx)
    };
    let persisted = persist_live_event(
        &ingest,
        &ev,
        raw_val,
        room.room_id().as_str(),
        enc_info.as_ref(),
        &recheck,
    )
    .await;
    if let (Err(EventWriteFailed::EventRow), Some(gaps)) = (persisted, &ctx.gaps) {
        gaps.stage_live_write_failure(room.room_id().as_str(), ev.event_id().as_str())
            .await;
    }
    // After trying to store the event, and whether or not that worked: a send
    // still `sending` records the event ID here, and if this record fails the
    // stored row is what a later settlement or sweep finds (ADR 0143 section
    // 2).
    if let Some(observed) = observed_send {
        crate::media_reconcile::reconcile(
            &ctx,
            room.room_id().as_str(),
            ev.event_id().as_str(),
            observed,
        )
        .await;
    }
    if let Some(receipt) = message_receipt {
        crate::media_reconcile::confirm_message_receipt(
            &ctx,
            room.room_id().as_str(),
            ev.event_id().as_str(),
            receipt,
        )
        .await;
    }
    if let Some(target) = redaction_target {
        crate::state_redaction::queue_redaction_hint(&ctx, room.room_id(), &target).await;
    }
}

/// Persist one event fetched by history backfill (M10). Back-pagination
/// (`/messages`) does not dispatch through `add_event_handler`, so the backfill
/// driver calls this to run each paged event through the same ingestion path as
/// live sync — minus the live `/v1/ws` emit (see [`persist_event_core`]).
/// `position` is where the event belongs in arrival order, since its row is
/// stored after newer ones (#1612); `None` leaves it at the row's own id.
/// A paged event that the SDK could not decrypt (keys not yet imported) arrives
/// as a UTD, exactly as on the live path; the re-decryption queue back-fills it
/// once keys arrive.
///
/// Returns whether the row was inserted and, for a UTD, the stored row and the
/// SDK's reason for it, for the caller to record with the rest of its page in
/// one write ([`redecrypt::record_utd_reasons`]). An event skipped because it
/// can never be stored (it does not parse, its room was purged, or the store
/// rejects its values) is an empty [`Persisted`]. Any other failed write is
/// [`EventWriteFailed`].
///
/// A failed paged decrypt gets no per-row recheck here. A backfill can
/// store thousands of permanently undecryptable rows, and each re-check would
/// be another SDK decrypt attempt (and warning) for a row that cannot succeed.
/// The backfill driver instead re-checks, once per page, only the sessions
/// whose keys arrived while the page was written
/// ([`redecrypt::KeyArrivalWatch`], #947).
/// A successful redelivery of a stored UTD retries the original ciphertext
/// and can emit a recovery update for the existing row.
#[must_use = "a backfilled UTD's reason is recorded by the caller"]
pub(crate) async fn persist_backfilled_event(
    ctx: &PersistContext,
    room: &Room,
    tev: &matrix_sdk::deserialized_responses::TimelineEvent,
    position: Option<i64>,
) -> Result<Persisted, EventWriteFailed> {
    if skip_departed_room_ingestion(ctx, room) {
        crate::media_reconcile::reconcile_unstored(
            ctx,
            room.room_id().as_str(),
            tev.raw().json().get(),
        )
        .await;
        return Ok(Persisted::default());
    }
    let raw = tev.raw();
    let ev: AnySyncTimelineEvent = match raw.deserialize() {
        Ok(ev) => ev,
        Err(err) => {
            tracing::warn!(
                account_id = %ctx.account_id,
                error = %err,
                "failed to deserialize backfilled event; skipping"
            );
            return Ok(Persisted::default());
        }
    };
    let Some(raw_val) = parse_raw_json(raw.json().get(), ctx.account_id, "backfilled event") else {
        return Ok(Persisted::default());
    };
    // A page fetched by this device carries its transaction IDs too, as when
    // gap fill (ADR 0140) brings back an event a limited sync skipped.
    let observed_send =
        crate::media_reconcile::observed_send(&raw_val, ev.sender().as_str(), &ctx.local_user_id);
    let message_receipt =
        crate::media_reconcile::message_receipt(&raw_val, ev.sender().as_str(), &ctx.local_user_id);
    // The paged event already carries the SDK's failure reason.
    let ingest = Ingest {
        backfilled_at: position,
        ..ingest_from(ctx)
    };
    let persisted = persist_event_core(
        &ingest,
        &ev,
        raw_val,
        room.room_id().as_str(),
        tev.encryption_info().map(|info| info.as_ref()),
        UtdCheck::Known(redecrypt::utd_reason(tev), &LocalUtdRecheck { room, ctx }),
    )
    .await;
    // As on the live path, the send is reconciled whether or not the event
    // was stored; a failed write is still reported to the page afterwards.
    if let Some(observed) = observed_send {
        crate::media_reconcile::reconcile(
            ctx,
            room.room_id().as_str(),
            ev.event_id().as_str(),
            observed,
        )
        .await;
    }
    if let Some(receipt) = message_receipt {
        crate::media_reconcile::confirm_message_receipt(
            ctx,
            room.room_id().as_str(),
            ev.event_id().as_str(),
            receipt,
        )
        .await;
    }
    let persisted = persisted?;
    #[cfg(test)]
    if ctx.ingestion.bridge_spike {
        return redecrypt::recover_paged_bridge(ctx, room, tev, persisted).await;
    }
    Ok(persisted)
}

/// How [`persist_event_core`] learns why a UTD could not be decrypted (ADR 0136
/// decision 2), which also selects the live or the backfill path.
enum UtdCheck<'a> {
    /// The live path. The SDK's event handler passes no failure reason, so a
    /// UTD gets one local decryption retry after its row is written, and the
    /// retry's reason is recorded and carried on the live frame.
    ///
    /// The retry also closes a race: the SDK tried to decrypt this event before
    /// the row was written. If its megolm key landed in between (a backup
    /// download or a to-device key racing the event), the key-arrival drain in
    /// `redecrypt::run` ran against a table that did not have the row yet and
    /// will not run again, so the row would stay a UTD until the next restart
    /// (#938).
    ///
    /// [`persist_live_event`] passes this variant, and its tests do too.
    /// Those tests do not call [`persist_timeline_event`] (#1220).
    Recheck(&'a dyn PersistedUtdRecheck),
    /// The backfill path: the SDK's reason for a paged UTD, handed back to the
    /// caller to record with its page. A successful redelivery that encounters
    /// a stored UTD can publish a recovery after retrying that original row.
    Known(Option<axon_core::UtdReason>, &'a dyn PersistedUtdRecheck),
}

/// One local decryption attempt for a stored UTD.
///
/// [`persist_event_core`] calls this once for a live `m.room.encrypted` row
/// and on a successful redelivery of a stored UTD. [`LocalUtdRecheck`] is the production
/// implementation; it delegates to [`redecrypt::recheck_persisted_utd`].
#[async_trait]
trait PersistedUtdRecheck: Send + Sync {
    async fn recheck(&self, row: &PendingUtd) -> redecrypt::Attempt;
}

/// One local decrypt of a newly pending or redelivered row.
struct LocalUtdRecheck<'a> {
    room: &'a Room,
    ctx: &'a PersistContext,
}

#[async_trait]
impl PersistedUtdRecheck for LocalUtdRecheck<'_> {
    async fn recheck(&self, row: &PendingUtd) -> redecrypt::Attempt {
        let ctx = self.ctx;
        let Some(room) = ctx.ingestion_room(self.room, &row.event_id) else {
            return redecrypt::Attempt::WriteFailed;
        };
        redecrypt::recheck_persisted_utd(&room, &ctx.store, ctx.account_id, row, ctx.index.as_ref())
            .await
    }
}

/// The event-row writes [`persist_event_core`] makes.
///
/// [`Store`] is the production adapter. A test supplies its own so the re-check
/// above can be counted without Postgres: an ignored database test would miss
/// pull requests the same way the gap in #949 did.
///
/// Not object-safe on purpose. A generic bound keeps these calls from boxing a
/// future on every event; only the `dyn` re-check above has to. The `Send`
/// bound is what an `async fn` in a trait does not promise on its own.
trait TimelineWrite: Send + Sync {
    fn upsert_event_outcome<'a>(
        &'a self,
        ev: &'a NewEvent<'_>,
        backfilled_at: Option<i64>,
    ) -> impl Future<Output = Result<TimelineWriteOutcome, StoreError>> + Send + 'a;
    fn insert_event_ciphertext<'a>(
        &'a self,
        row: &'a EventCiphertext<'_>,
    ) -> impl Future<Output = Result<(), StoreError>> + Send + 'a;
    fn upsert_decrypted_event<'a>(
        &'a self,
        ev: &'a NewEvent<'_>,
        backfilled_at: Option<i64>,
        row: &'a EventCrypto<'_>,
    ) -> impl Future<Output = Result<TimelineWriteOutcome, StoreError>> + Send + 'a;
    /// Announce the polls a stored event affects ([`crate::polls`]).
    fn publish_affected_polls<'a>(
        &'a self,
        live_tx: &'a broadcast::Sender<LiveFrame>,
        account_id: Uuid,
        event_id: &'a str,
    ) -> impl Future<Output = ()> + Send + 'a;
}

impl TimelineWrite for Store {
    async fn upsert_event_outcome(
        &self,
        ev: &NewEvent<'_>,
        backfilled_at: Option<i64>,
    ) -> Result<TimelineWriteOutcome, StoreError> {
        if ev.event_type == "m.room.encrypted" {
            self.upsert_pending_event(ev, backfilled_at, crate::megolm_replay::message_bytes)
                .await
        } else {
            Store::upsert_event_outcome(self, ev, backfilled_at)
                .await
                .map(|event| TimelineWriteOutcome::Stored(event, None))
        }
    }

    async fn insert_event_ciphertext(&self, row: &EventCiphertext<'_>) -> Result<(), StoreError> {
        Store::insert_event_ciphertext(self, row).await
    }

    async fn upsert_decrypted_event(
        &self,
        ev: &NewEvent<'_>,
        backfilled_at: Option<i64>,
        row: &EventCrypto<'_>,
    ) -> Result<TimelineWriteOutcome, StoreError> {
        Store::upsert_decrypted_event(self, ev, backfilled_at, row).await
    }

    async fn publish_affected_polls(
        &self,
        live_tx: &broadcast::Sender<LiveFrame>,
        account_id: Uuid,
        event_id: &str,
    ) {
        crate::polls::publish_affected(self, live_tx, account_id, &[event_id.to_owned()]).await;
    }
}

/// What [`persist_event_core`] needs from the account run, apart from the event
/// itself. Split out of [`PersistContext`] so a test can drive the ingest path
/// without a connected [`Store`].
struct Ingest<'a, S: TimelineWrite> {
    account_id: Uuid,
    rows: &'a S,
    /// The arrival position for an event backfill stores (#1612).
    backfilled_at: Option<i64>,
    #[cfg(test)]
    bridge_store: Option<&'a Store>,
    live_tx: &'a broadcast::Sender<LiveFrame>,
    index: Option<&'a IndexHandle>,
    /// [`LiveEvent::notifies`] for the live frame. Backfill emits no frame.
    notifies: bool,
}

fn ingest_from(ctx: &PersistContext) -> Ingest<'_, Store> {
    Ingest {
        account_id: ctx.account_id,
        rows: &ctx.store,
        backfilled_at: None,
        #[cfg(test)]
        bridge_store: ctx.ingestion.bridge_spike.then_some(&ctx.store),
        live_tx: &ctx.live_tx,
        index: ctx.index.as_ref(),
        notifies: false,
    }
}

/// Persist one event from the live sync handler.
///
/// [`persist_timeline_event`] is that handler. It builds [`LocalUtdRecheck`]
/// from the room and calls this with [`ingest_from`]. The re-check variant is
/// fixed here: a UTD is attempted once after its row is written. Backfill does
/// not call this. It passes the SDK's reason to [`persist_event_core`] as
/// [`UtdCheck::Known`] and emits no new timeline frame.
///
/// The unit tests call this function with their own [`PersistedUtdRecheck`].
/// Changing the variant here to [`UtdCheck::Known`], or dropping the attempt,
/// fails `cargo test` (#949). That is the live re-check #938 added.
/// The tests do not call [`persist_timeline_event`], so that handler can stop
/// using this function without a test failing (#1220).
async fn persist_live_event<S: TimelineWrite>(
    ingest: &Ingest<'_, S>,
    ev: &AnySyncTimelineEvent,
    raw_val: serde_json::Value,
    room_id: &str,
    enc_info: Option<&EncryptionInfo>,
    recheck: &dyn PersistedUtdRecheck,
) -> Result<Persisted, EventWriteFailed> {
    persist_event_core(
        ingest,
        ev,
        raw_val,
        room_id,
        enc_info,
        UtdCheck::Recheck(recheck),
    )
    .await
}

/// Persist one timeline event — live ([`UtdCheck::Recheck`]) or backfilled
/// ([`UtdCheck::Known`]) — through the shared ingestion path: the hot columns,
/// `upsert_event` (which transactionally appends the M8/M9 search-outbox
/// obligation), and the crypto sibling rows. Only the live path emits a `/v1/ws`
/// frame: replaying deep history through the live bus would flood subscribers
/// with old events mislabeled as just-arrived, and backfilled history reaches
/// clients through timeline reads (M8) and search (M9) instead — both driven by
/// `upsert_event`, not the emit.
///
/// On the live path a UTD's failure reason is recorded before the emit, so the
/// frame carries it. On the backfill path it is returned, with the stored row,
/// for the caller to record. A failed event-row write is [`EventWriteFailed`],
/// unless the database rejected the event's values: that one is logged at
/// ERROR and skipped.
async fn persist_event_core<S: TimelineWrite>(
    ingest: &Ingest<'_, S>,
    ev: &AnySyncTimelineEvent,
    raw_val: serde_json::Value,
    room_id: &str,
    enc_info: Option<&EncryptionInfo>,
    utd: UtdCheck<'_>,
) -> Result<Persisted, EventWriteFailed> {
    // Extract event_type as an owned String so raw_val can be moved into NewEvent below.
    let event_type: String = raw_val
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let is_utd = event_type == "m.room.encrypted";
    // An event that is still `m.room.encrypted` at dispatch is one the SDK could
    // not decrypt (a UTD): its `content` is the megolm ciphertext envelope, not
    // plaintext. Persist `content = NULL` so the column means "decrypted payload"
    // — `content IS NOT NULL` is then a true decrypted signal, and the
    // re-decryption queue can find pending UTDs by `content IS NULL`. The full
    // ciphertext (incl. `session_id`) is preserved in `raw_event` for re-decryption.
    // Once the SDK decrypts a megolm event it dispatches it with the cleartext
    // type, so this branch is skipped and the real plaintext content is stored.
    let content = if is_utd {
        None
    } else {
        raw_val.get("content").cloned()
    };
    // For a UTD, lift the megolm `session_id` into its own column so the
    // re-decryption queue can match arriving room keys to this row without
    // re-parsing the envelope. Owned (not borrowed from `raw_val`) so `raw_val`
    // can still move into `raw_event` below.
    let megolm_session_id: Option<String> = if is_utd {
        crate::redecrypt::megolm_session_id(&raw_val).map(str::to_owned)
    } else {
        None
    };
    // Hot columns. `redacts` applies to redaction events (never encrypted);
    // `relates_to` / `decrypted_body_text` come from the plaintext content, so
    // they're only available once decrypted (a re-decrypted UTD picks them up via
    // the re-decryption back-fill, not here). Owned so raw_val can still move.
    let redacts: Option<String> = crate::meta::redacts(&raw_val).map(str::to_owned);
    let relates_to = content.as_ref().and_then(crate::meta::relates_to);
    let decrypted_body_text: Option<String> = content
        .as_ref()
        .and_then(|c| crate::meta::body_text(&event_type, c));
    // Capture the ciphertext envelope before raw_val is moved — only UTDs carry it.
    let ciphertext = if is_utd {
        raw_val.get("content").cloned()
    } else {
        None
    };
    let origin_ts = saturating_i64(u64::from(ev.origin_server_ts().0));
    let event_id = ev.event_id().as_str().to_owned();
    let room_id = room_id.to_owned();
    let state_key = raw_val
        .get("state_key")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let prev_content = crate::meta::prev_content(&raw_val);

    let new_ev = NewEvent {
        event_id: &event_id,
        room_id: &room_id,
        account_id: ingest.account_id,
        sender: ev.sender().as_str(),
        origin_ts,
        event_type: &event_type,
        content,
        raw_event: raw_val,
        megolm_session_id: megolm_session_id.as_deref(),
        redacts: redacts.as_deref(),
        relates_to,
        decrypted_body_text: decrypted_body_text.as_deref(),
    };

    // The returned id is the event's arrival order, which the live frame carries
    // so a `/v1/ws` subscriber and a later timeline read agree on it (ADR 0089).
    // Don't write sibling rows if the event row didn't land — they FK to it.
    let result = match enc_info {
        Some(info) => {
            let meta = crate::meta::crypto_meta(info);
            ingest
                .rows
                .upsert_decrypted_event(
                    &new_ev,
                    ingest.backfilled_at,
                    &meta.as_event_crypto(ingest.account_id, &event_id),
                )
                .await
        }
        #[cfg(test)]
        None if let Some(store) = ingest.bridge_store.filter(|_| is_utd) => {
            let write = store
                .upsert_pending_for_bridge(
                    &new_ev,
                    ingest.backfilled_at,
                    crate::megolm_replay::message_bytes,
                )
                .await;
            // Only this writer can match a pending envelope with refreshed
            // metadata. The page's SDK decision applies to the original row.
            match (write, &utd) {
                (Ok(TimelineWriteOutcome::Pending(row)), UtdCheck::Known(reason, _)) => {
                    return Ok(Persisted {
                        utd: reason.clone().map(|reason| (row, reason)),
                        ..Persisted::default()
                    });
                }
                (result, _) => result,
            }
        }
        None => {
            ingest
                .rows
                .upsert_event_outcome(&new_ev, ingest.backfilled_at)
                .await
        }
    };
    let (upserted, stored_trust) = match result {
        Ok(TimelineWriteOutcome::Stored(upserted, trust)) => (upserted, trust),
        Ok(TimelineWriteOutcome::Pending(row)) => {
            let (UtdCheck::Recheck(recheck) | UtdCheck::Known(_, recheck)) = utd;
            match recheck.recheck(&row).await {
                redecrypt::Attempt::Decrypted(Some(order)) => {
                    redecrypt::publish_decrypted(
                        ingest.live_tx,
                        ingest.account_id,
                        &room_id,
                        &event_id,
                        order,
                    );
                    ingest
                        .rows
                        .publish_affected_polls(ingest.live_tx, ingest.account_id, &event_id)
                        .await;
                }
                redecrypt::Attempt::WriteFailed => return Err(EventWriteFailed::ExistingUtd),
                _ => {}
            }
            return Ok(Persisted::default());
        }
        Ok(TimelineWriteOutcome::Mismatch) => {
            tracing::debug!(account_id = %ingest.account_id, %room_id, %event_id, "decryption differs from stored event");
            return Ok(Persisted::default());
        }
        Err(err) if !err.is_value_rejection() => {
            tracing::warn!(
                account_id = %ingest.account_id,
                event_id = %event_id,
                room_id = %room_id,
                reason = err.diagnostic_reason(),
                "failed to persist event"
            );
            return Err(EventWriteFailed::EventRow);
        }
        Err(err) => {
            // The database rejects this event's values, so a retry fails the
            // same way and a pager must not wait for it: the event is lost, as
            // one that does not parse is.
            tracing::error!(
                account_id = %ingest.account_id,
                event_id = %event_id,
                room_id = %room_id,
                reason = err.diagnostic_reason(),
                "the store rejects this event's values; skipping it"
            );
            return Ok(Persisted::default());
        }
    };
    let arrival_order = upserted.arrival_order;
    let created = upserted.created;
    let may_affect_poll = created && crate::polls::may_affect_poll(&event_type, &new_ev.raw_event);
    tracing::debug!(
        account_id = %ingest.account_id,
        event_id = %event_id,
        room_id = %room_id,
        event_type = event_type.as_str(),
        arrival_order,
        "persisted event"
    );

    // Poke the search indexer (M9). The durable indexing obligation — this
    // event's own document plus any relation/redaction *target* whose document it
    // changes — was already written to `search_outbox` transactionally by
    // `upsert_event`, so this is only a best-effort wakeup hint: a dropped notify
    // costs nothing because the next drain (a later notify, the periodic tick, or a
    // restart) still applies the on-disk obligation.
    if let Some(index) = ingest.index {
        index.notify();
    }

    // Only the redundant ciphertext copy is best-effort. The pending
    // event row already contains the complete encrypted envelope.
    persist_event_ciphertext(
        ingest.rows,
        ingest.account_id,
        &event_id,
        &room_id,
        ciphertext,
    )
    .await;

    let pending_utd = redecrypt::pending_utd_for_persisted(
        upserted.id,
        &event_type,
        &event_id,
        &room_id,
        &new_ev.raw_event,
    );
    let emit_live = matches!(utd, UtdCheck::Recheck(_));
    let (utd_reason, decrypted_arrival_order) = match (pending_utd, utd) {
        (Some(row), UtdCheck::Recheck(recheck)) => match recheck.recheck(&row).await {
            redecrypt::Attempt::StillUtd(reason) => (Some(reason), None),
            redecrypt::Attempt::Decrypted(arrival_order) => (None, arrival_order),
            redecrypt::Attempt::Failed | redecrypt::Attempt::WriteFailed => (None, None),
        },
        // Every stored UTD, session id or not: the SDK already classified it.
        (Some(row), UtdCheck::Known(Some(reason), _)) => {
            return Ok(Persisted {
                created,
                utd: Some((row, reason)),
                may_affect_poll,
            })
        }
        _ => (None, None),
    };

    // Fan the event out to any live `/v1/ws` subscribers. Skip the work entirely
    // when nobody is listening (the common case for a headless server) so we
    // don't clone the content needlessly. `send` errors only when there are no
    // receivers — harmless to ignore (a receiver may have dropped between the
    // count check and the send), and never fatal to sync.
    if emit_live && ingest.live_tx.receiver_count() > 0 {
        // The effective stored verdict, so a live subscriber and a subsequent
        // timeline read agree. `None` for UTDs (no `enc_info` yet) and unencrypted
        // events.
        let _ = ingest.live_tx.send(LiveFrame::Timeline(LiveEvent {
            account_id: ingest.account_id,
            event_id: event_id.clone(),
            room_id: room_id.clone(),
            sender: ev.sender().as_str().to_owned(),
            state_key: state_key.clone(),
            prev_content,
            arrival_order,
            origin_ts,
            event_type: event_type.clone(),
            content: new_ev.content.clone(),
            body: decrypted_body_text.clone(),
            relates_to: new_ev.relates_to.clone(),
            sender_trust: stored_trust,
            utd_reason,
            notifies: ingest.notifies,
        }));
    }
    // This recheck runs before the first live frame so it can supply a failure
    // reason. When it succeeds, publish the update after that frame.
    if let Some(arrival_order) = decrypted_arrival_order {
        redecrypt::publish_decrypted(
            ingest.live_tx,
            ingest.account_id,
            &room_id,
            &event_id,
            arrival_order,
        );
    }
    // After the event's own frames: a client shows a new poll's text until this
    // makes it read the poll. An event that just decrypted may have turned into
    // anything, so the store decides.
    if emit_live && (may_affect_poll || decrypted_arrival_order.is_some()) {
        ingest
            .rows
            .publish_affected_polls(ingest.live_tx, ingest.account_id, &event_id)
            .await;
    }
    Ok(Persisted {
        created,
        utd: None,
        may_affect_poll,
    })
}

async fn persist_event_ciphertext<S: TimelineWrite>(
    rows: &S,
    account_id: Uuid,
    event_id: &str,
    room_id: &str,
    ciphertext: Option<serde_json::Value>,
) {
    if let Some(ciphertext) = ciphertext {
        let algorithm = ciphertext
            .get("algorithm")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let sender_key = ciphertext
            .get("sender_key")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let session_id = ciphertext
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let row = EventCiphertext {
            account_id,
            event_id,
            room_id,
            algorithm: &algorithm,
            sender_key: sender_key.as_deref(),
            session_id: session_id.as_deref(),
            ciphertext,
        };
        if let Err(err) = rows.insert_event_ciphertext(&row).await {
            tracing::warn!(%account_id, event_id, error = %err, "failed to persist ciphertext sibling");
        }
    }
}

/// A missing redacted_because marker is not proof of original content.
pub(crate) fn state_redaction_evidence<'a>(
    ev: &AnySyncStateEvent,
    raw: &'a serde_json::Value,
) -> RoomStateRedaction<'a> {
    if ev.is_redacted() {
        RoomStateRedaction::Redacted {
            event_id: raw
                .pointer("/unsigned/redacted_because/event_id")
                .and_then(serde_json::Value::as_str),
        }
    } else {
        RoomStateRedaction::Unknown
    }
}

/// Event handler: project a room-state event into the `room_state` table (the
/// derived current-value view, maintained by upsert). The raw state event is
/// also persisted to `events` by [`persist_timeline_event`]; this writes the
/// resolved tuple a room-summary read needs. Identity fields come from the typed
/// event; `type`/`state_key`/`content` from the raw JSON so the exact content
/// (incl. unknown fields) is preserved.
async fn persist_room_state_event(
    ev: AnySyncStateEvent,
    room: Room,
    raw: RawEvent,
    Ctx(ctx): Ctx<PersistContext>,
) {
    let Some(raw_val) = parse_raw_json(raw.get(), ctx.account_id, "state event") else {
        return;
    };
    persist_room_state_value(ev, &raw_val, room.room_id(), &room.client(), &ctx).await;
}

/// Shared projection for ordinary SDK state and the isolated supplementary
/// state transport.
/// The latter never feeds a sync response into the SDK's room/summary store.
pub(crate) async fn persist_room_state_value(
    ev: AnySyncStateEvent,
    raw_val: &serde_json::Value,
    room_id: &RoomId,
    client: &Client,
    ctx: &PersistContext,
) {
    let event_type = raw_val
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    // Singleton state (m.room.name, m.room.topic) carries state_key "".
    let state_key = raw_val
        .get("state_key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    let content = raw_val.get("content").cloned();
    let evidence = state_redaction_evidence(&ev, raw_val);
    let event_id = ev.event_id().as_str().to_owned();
    let sender = ev.sender().as_str().to_owned();
    let origin_ts = saturating_i64(u64::from(ev.origin_server_ts().0));

    let upsert = RoomStateUpsert {
        account_id: ctx.account_id,
        room_id: room_id.as_str(),
        event_type: &event_type,
        state_key: &state_key,
        event_id: &event_id,
        sender: &sender,
        origin_ts,
        content,
    };
    if !upsert.is_local_departure(Some(ctx.local_user_id.as_ref()))
        && client
            .get_room(room_id)
            .is_some_and(|room| skip_departed_room_ingestion(ctx, &room))
    {
        return;
    }
    match ctx
        .store
        .upsert_room_state_with_redaction_and_purge(
            &upsert,
            Some(ctx.local_user_id.as_ref()),
            evidence,
            ctx.purge_on_leave,
        )
        .await
    {
        Err(err) => {
            tracing::warn!(account_id = %ctx.account_id, room_id = %room_id, event_type = event_type.as_str(), error = %err, "failed to persist room state");
        }
        Ok(changes) => {
            tracing::debug!(account_id = %ctx.account_id, room_id = %room_id, event_type = event_type.as_str(), state_key = state_key.as_str(), event_id = %event_id, evidence = ?evidence, changed = changes.changed, "persisted room state");
            if changes.changed {
                mark_room_state_changes(
                    ctx,
                    room_id,
                    &upsert,
                    matches!(evidence, RoomStateRedaction::Redacted { .. }),
                    changes.space_member_changed,
                )
                .await;
            }
            // Redactions stored before the state that proves them.
            crate::polls::publish_affected(
                &ctx.store,
                &ctx.live_tx,
                ctx.account_id,
                &changes.redacted_poll_events,
            )
            .await;
        }
    }

    if matches!(evidence, RoomStateRedaction::Unknown)
        && crate::state_redaction::STATE_TYPES.contains(&event_type.as_str())
    {
        crate::state_redaction::queue_state_hint(ctx, client, room_id, &event_type, &event_id)
            .await;
    }

    // Local leave/ban and its purge intent commit together in the store. The
    // supervised worker is notified immediately, keeping bulk cleanup off sync.
}

/// Invalidate projections after either state ingestion or redaction repair
/// commits. For claims without a reciprocal link, only membership and power
/// changes in the parent space affect verification.
pub(crate) async fn mark_room_state_changes(
    ctx: &PersistContext,
    room_id: &RoomId,
    state: &RoomStateUpsert<'_>,
    redacted: bool,
    space_member_changed: bool,
) {
    let (event_type, state_key) = (state.event_type, state.state_key);
    if axon_core::room_details::is_metadata_state(event_type, state_key) {
        ctx.room_details
            .mark(room_id.as_str(), RoomDetailSource::Metadata);
    }
    // Roles are resolved at read time. A changed power level or creator
    // can move a member into or out of a min_level page without a join.
    let member_change = if event_type == "m.room.member" {
        state_key == ctx.local_user_id.as_ref() ||
            ctx.store.member_change_visible(state, redacted).await.unwrap_or_else(|error| {
                tracing::warn!(account_id = %ctx.account_id, %room_id, reason = error.diagnostic_reason(), "member comparison failed; invalidating page");
                true
            })
    } else {
        state_key.is_empty() && matches!(event_type, "m.room.create" | "m.room.power_levels")
    };
    if member_change {
        ctx.room_details
            .mark(room_id.as_str(), RoomDetailSource::Members);
    }
    if state_key.is_empty() && matches!(event_type, "m.room.create" | "m.room.power_levels") {
        crate::polls::publish_ended_by_others(
            &ctx.store,
            &ctx.live_tx,
            ctx.account_id,
            room_id.as_str(),
        )
        .await;
    }
    if event_type == "m.room.pinned_events" && state_key.is_empty() {
        ctx.room_details
            .mark(room_id.as_str(), RoomDetailSource::Pinned);
    }
    if axon_core::image_pack::is_room_pack_type(event_type) {
        ctx.room_details
            .mark(room_id.as_str(), RoomDetailSource::ImagePacks);
    }
    let graph_change = match event_type {
        "m.space.child" | "m.space.parent" => true,
        "m.room.create" | "m.room.tombstone" | "m.room.power_levels" => state_key.is_empty(),
        "m.room.member" => state_key == ctx.local_user_id.as_ref() || space_member_changed,
        _ => false,
    };
    if graph_change {
        ctx.room_details
            .mark(room_id.as_str(), RoomDetailSource::SpaceGraph);
    }
}

/// Event handler: per-room account data (fully-read markers, tags, …) → the
/// `account_data` table, scoped to the room.
async fn persist_room_account_data(
    _ev: AnyRoomAccountDataEvent,
    room: Room,
    raw: RawEvent,
    Ctx(ctx): Ctx<PersistContext>,
) {
    if skip_departed_room_ingestion(&ctx, &room) {
        return;
    }
    let room_id = room.room_id().as_str().to_owned();
    persist_account_data(&ctx, Some(&room_id), &raw).await;
}

/// Event handler: global (account-wide) account data (push rules, m.direct,
/// ignored users, …) → the `account_data` table, global scope. No `Room` arg —
/// global account data has no room.
async fn persist_global_account_data(
    _ev: AnyGlobalAccountDataEvent,
    raw: RawEvent,
    Ctx(ctx): Ctx<PersistContext>,
) {
    persist_account_data(&ctx, None, &raw).await;
}

/// Shared account-data upsert for both scopes. `room_id = None` is global.
/// Account-data events carry only `type` + `content` (no event_id/sender/ts),
/// both read from the raw JSON; `content` is required (the column is NOT NULL).
async fn persist_account_data(ctx: &PersistContext, room_id: Option<&str>, raw: &RawEvent) {
    let Some(raw_val) = parse_raw_json(raw.get(), ctx.account_id, "account data") else {
        return;
    };
    let event_type = raw_val
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let Some(content) = raw_val.get("content").cloned() else {
        tracing::warn!(account_id = %ctx.account_id, event_type = event_type.as_str(), "account data event has no content; skipping");
        return;
    };

    // Persist every type (the table is the archive). Fan out only the
    // list-driving signals ADR 0103 named and the image-pack types (ADR 0156)
    // — a full-account sync otherwise
    // floods the live bus with `m.push_rules`, SSSS blobs, and per-room
    // `m.fully_read` (ADR 0056's fail-closed allowlist, one layer up).
    let live = account_data_type_is_live(&event_type);
    let content_for_frame = live.then(|| content.clone());
    let upsert = AccountDataUpsert {
        account_id: ctx.account_id,
        room_id,
        event_type: &event_type,
        content,
    };
    if let Err(err) = ctx.store.upsert_account_data(&upsert).await {
        tracing::warn!(account_id = %ctx.account_id, room_id = ?room_id, event_type = event_type.as_str(), error = %err, "failed to persist account data");
    } else {
        tracing::debug!(account_id = %ctx.account_id, room_id = ?room_id, event_type = event_type.as_str(), "persisted account data");
        if let Some(content) = content_for_frame {
            let _ = ctx
                .live_tx
                .send(LiveFrame::AccountDataChanged(AccountDataFrame {
                    account_id: ctx.account_id,
                    room_id: room_id.map(str::to_owned),
                    event_type: event_type.clone(),
                    content,
                }));
        }
    }
}

/// Types that fan out as `account_data.changed` (ADRs 0103 and 0156).
/// Everything else is stored and not pushed.
fn account_data_type_is_live(event_type: &str) -> bool {
    matches!(event_type, "m.tag" | "m.direct")
        || axon_core::image_pack::is_pack_account_data_type(event_type)
}

#[cfg(test)]
mod account_data_live_tests {
    use super::account_data_type_is_live;

    #[test]
    fn only_tag_direct_and_image_packs_fan_out() {
        for live in [
            "m.tag",
            "m.direct",
            "m.image_pack.rooms",
            "im.ponies.emote_rooms",
            "im.ponies.user_emotes",
        ] {
            assert!(account_data_type_is_live(live), "{live}");
        }
        assert!(!account_data_type_is_live("m.push_rules"));
        assert!(!account_data_type_is_live("m.fully_read"));
        assert!(!account_data_type_is_live("m.secret_storage.default_key"));
        assert!(!account_data_type_is_live(
            "m.megolm_backup.v1.aes-hmac-sha2"
        ));
    }
}

/// Context for the generic ephemeral-event passthrough (ADR 0056). Deliberately
/// separate from [`PersistContext`]: nothing here is persisted, so there is no
/// `store`/`index` to carry.
#[derive(Clone)]
struct EphemeralCtx {
    account_id: Uuid,
    /// Producer end of the live-event bus; [`forward_ephemeral_event`] publishes
    /// each allowlisted event to it for `/v1/ws` fan-out.
    live_tx: broadcast::Sender<LiveFrame>,
    /// Event types forwarded verbatim (`config.ephemeral_event_types`). An
    /// event type not in this set is dropped — fails closed.
    allowlist: Arc<HashSet<String>>,
}

/// A raw ephemeral event larger than this (JSON byte length, checked before
/// any parsing) is dropped rather than forwarded. `live_tx` is one broadcast
/// bus shared by every account this process syncs, so an oversized `m.typing`/
/// `m.receipt` EDU from one account's homeserver would otherwise cost every
/// other account's `/v1/ws` clients ring-buffer space and lag risk. Mirrors
/// the `RELATION_READ_CAP`/`REACTION_AGG_PAIR_CAP` bounds `axon-store` places
/// on similarly homeserver-influenced data.
const EPHEMERAL_EVENT_MAX_BYTES: usize = 262_144;

/// Build an [`EphemeralFrame`] from a raw ephemeral-room-event JSON body, or
/// `None` if the event's `type` is not on `allowlist` or `content` is missing.
/// A pure function (unlike the persist_* handlers, which inline their
/// parsing) so the allowlist behavior gets a fast, SDK-free unit test. Takes
/// `raw` by value so `content` can be moved out of it instead of cloned.
fn ephemeral_frame_from_raw(
    account_id: Uuid,
    room_id: Option<&str>,
    mut raw: serde_json::Value,
    allowlist: &HashSet<String>,
) -> Option<EphemeralFrame> {
    let event_type = raw
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    if !allowlist.contains(event_type.as_str()) {
        tracing::debug!(
            account_id = %account_id,
            event_type = event_type.as_str(),
            "ephemeral event type not on allowlist; skipping"
        );
        return None;
    }
    let Some(content) = raw.get_mut("content").map(serde_json::Value::take) else {
        tracing::warn!(
            account_id = %account_id,
            event_type = event_type.as_str(),
            "ephemeral event has no content; skipping"
        );
        return None;
    };
    Some(EphemeralFrame {
        account_id,
        room_id: room_id.map(str::to_owned),
        event_type,
        content,
    })
}

/// Event handler: forward an allowlisted ephemeral room event (`m.typing`,
/// `m.receipt`, …) verbatim onto the live-event bus (ADR 0056). Axon never
/// persists these — they are transient overlays with no store row — so unlike
/// the persist_* handlers above, this only touches the bus.
///
/// Takes `Raw<AnySyncEphemeralRoomEvent>` rather than the bare enum: it still
/// drives the same `HandlerKind::EphemeralRoomData` dispatch/routing, but the
/// SDK only has to capture the raw JSON bytes to build it, not fully
/// deserialize into the enum's variant tree — the handler discards the typed
/// event and re-parses the raw JSON itself below, so a second full parse
/// would otherwise be pure waste on every ephemeral event, in every room, in
/// every account.
async fn forward_ephemeral_event(
    _ev: Raw<AnySyncEphemeralRoomEvent>,
    room: Room,
    raw: RawEvent,
    Ctx(ctx): Ctx<EphemeralCtx>,
) {
    if ctx.live_tx.receiver_count() == 0 {
        return;
    }
    let json = raw.get();
    if json.len() > EPHEMERAL_EVENT_MAX_BYTES {
        tracing::warn!(
            account_id = %ctx.account_id,
            len = json.len(),
            cap = EPHEMERAL_EVENT_MAX_BYTES,
            "ephemeral event exceeds size cap; dropping"
        );
        return;
    }
    let Some(raw_val) = parse_raw_json(json, ctx.account_id, "ephemeral event") else {
        return;
    };
    let room_id = room.room_id().as_str();
    let Some(frame) =
        ephemeral_frame_from_raw(ctx.account_id, Some(room_id), raw_val, &ctx.allowlist)
    else {
        return;
    };
    let _ = ctx.live_tx.send(LiveFrame::Ephemeral(frame));
}

/// How often the sync loop re-derives the explicit subscription set, which is
/// what drops expired verification candidates from it (ADR 0040).
const VERIFICATION_POLL: Duration = Duration::from_secs(5);

/// How often [`watch_unread_counts`] re-walks every joined room as a
/// self-healing backstop (issue #313, ADR 0070). `room_info_notable_update_receiver`
/// is a lossy broadcast channel with no dedicated "notification count changed"
/// reason bit, so a `Lagged` gap could otherwise leave a room's cached count
/// stale until something else about that room changes.
const UNREAD_COUNTS_RESWEEP: Duration = Duration::from_secs(300);

/// Bound on concurrent `capture_unread_counts` calls within one
/// [`sweep_unread_counts`] pass, so an account with many joined rooms doesn't
/// fan out one Postgres round trip per room unbounded on every sweep.
const UNREAD_COUNTS_SWEEP_CONCURRENCY: usize = 8;

/// Bound on one upstream room probe in [`reconcile_upstream_rooms`] (ADR 0090).
/// A rejection from a purged room has been observed taking nearly 4s, so this is
/// generous — but it is a background sweep, and nothing waits on it.
const UPSTREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the upstream room probe, whose loop has other work, waits its turn
/// at a busy homeserver gate before deferring to its next pass (ADR 0122). A
/// shut gate defers it at once.
const GATE_TURN_WAIT: Duration = Duration::from_secs(10);

/// How many suspect rooms one reconcile pass probes. Each probe is an upstream
/// round trip, and suspicion accrues only from a *failed* room-scoped call, so
/// the queue is normally empty; a backlog drains a few rooms per
/// [`UNREAD_COUNTS_RESWEEP`] rather than bursting.
const UPSTREAM_PROBES_PER_SWEEP: usize = 8;

/// Why a room must not carry an unread count at all, or `None` when it may.
///
/// Both cases are rooms the account is still nominally joined to, whose counts
/// can never again be corrected by reading them:
///
/// - **Absent upstream** (ADR 0090): the homeserver no longer serves the room, so
///   no read receipt can land and matrix-sdk will never recompute. Confirmed by
///   [`reconcile_upstream_rooms`]'s probe, not guessed from one failure.
/// - **Tombstoned**: the room has been replaced, and `Store::list_rooms` already
///   hides it — so a count here is invisible to clients but still sums into
///   totals and sits in the table forever. Its successor carries the
///   conversation, and any unread state belongs there.
///
/// `is_tombstoned` must be decided the way `Store::list_rooms` decides to hide —
/// on the *presence* of an `m.room.tombstone` state event, not on whether a
/// successor can be read out of it. A tombstone whose `replacement_room` is
/// missing, or one that has been redacted, still hides the room from every
/// client while yielding no successor; inferring from the successor would leave
/// exactly those rooms accruing an unreadable count forever, which is the bug
/// ADR 0090 exists to fix.
///
/// Nothing tests that, and this function's own tests cannot: by the time a
/// `bool` reaches here, the choice of predicate has already been made at the
/// call site. Swapping `is_tombstoned()` back for `successor_room().is_some()`
/// is green today. Issue #164 tracks the missing seam.
fn unread_suppression_reason(is_gone_upstream: bool, is_tombstoned: bool) -> Option<&'static str> {
    if is_gone_upstream {
        Some("room is absent upstream")
    } else if is_tombstoned {
        Some("room has been tombstoned")
    } else {
        None
    }
}

/// Whether an upstream probe's outcome proves the homeserver does not serve the
/// room (ADR 0090).
///
/// Only a *client* rejection counts — `403` (we are not in a room the server
/// does know) or `404` (it knows no such room or route). Everything else is
/// inconclusive by construction: a `5xx` is the homeserver failing, not
/// answering, and Synapse reports its own internal errors as `M_UNKNOWN` exactly
/// like the `404 M_UNKNOWN` a purged room produces — so classifying on the
/// error *kind* rather than the status would let a server-side outage mark live
/// rooms gone. A transport failure carries no status at all and reaches here as
/// `None`.
fn probe_proves_room_absent(status: Option<u16>) -> bool {
    matches!(status, Some(403) | Some(404))
}

/// What one upstream probe settled (ADR 0090).
///
/// Three outcomes, deliberately not two. An earlier version carried a
/// `bool` "absent", which made `Reachable` and `Inconclusive` the same value and
/// cleared the suspect row for both — so a transient `502` during an outage
/// erased the suspicion on a genuinely purged room, destroyed its
/// `first_flagged_at`, dropped it out of `suspect_upstream_rooms` (only
/// `suspect` rows are re-probed), and logged *"suspect room answered upstream"*
/// while doing it. Nothing but the user re-opening the room would put it back,
/// which is the opposite of the unattended reconcile this ADR promises. Keep
/// these three distinct: "it answered" and "we could not tell" are not the same
/// fact, and only one of them is evidence.
#[derive(Debug, PartialEq, Eq)]
enum ProbeVerdict {
    /// The homeserver served the room. Clears any suspicion.
    Reachable,
    /// A client rejection proves the homeserver does not serve it.
    Absent,
    /// The homeserver failed rather than answered, or never answered. Proves
    /// nothing; the row stays `suspect` for a later pass.
    Inconclusive,
}

/// Classify a probe's result. Split from the probe itself so the three-way
/// decision is testable without a homeserver — the predicate it wraps was always
/// unit-tested, while the branch consuming it was not, which is how the
/// two-outcome version shipped green.
fn probe_verdict<T, E>(outcome: &Result<T, E>, status: Option<u16>) -> ProbeVerdict {
    match outcome {
        Ok(_) => ProbeVerdict::Reachable,
        Err(_) if probe_proves_room_absent(status) => ProbeVerdict::Absent,
        Err(_) => ProbeVerdict::Inconclusive,
    }
}

/// How often [`watch_invites`] re-walks `invited_rooms()` as a self-healing
/// backstop (ADR 0091). Same interval as unread counts: the notable-update
/// receiver is lossy and has no dedicated "invite changed" reason bit.
const INVITES_RESWEEP: Duration = Duration::from_secs(300);

/// Bound on concurrent `capture_invite` calls within one [`sweep_invites`]
/// pass. Pending invites are usually a handful; the cap is for a backlog of
/// unsolicited invites, not a 1755-room joined list.
const INVITES_SWEEP_CONCURRENCY: usize = 8;

/// matrix-sdk's read-receipt position for a room: the receipt its counts are
/// anchored on, and the receipts it could not match to an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ReceiptState {
    active: Option<String>,
    pending: Vec<String>,
}

impl ReceiptState {
    /// Every receipt matrix-sdk knows about has been matched to an event.
    fn settled(&self) -> bool {
        self.pending.is_empty()
    }

    /// Every event these receipts name.
    fn named(&self) -> Vec<String> {
        self.pending.iter().chain(&self.active).cloned().collect()
    }
}

/// The two facts [`pending_receipts_stale`] needs, behind a seam so the
/// release/hold decision is testable without a live matrix-sdk room or
/// Postgres. [`RoomReceiptEvidence`] is the production implementation.
trait ReceiptEvidence {
    /// Whether matrix-sdk's in-memory linked chunk — the one its counts are
    /// computed over — currently holds `event_id`.
    async fn in_chunk(&self, event_id: &str) -> bool;
    /// Whether every one of `candidates` is an event axon holds that precedes
    /// `anchor` (see [`Store::events_precede`]).
    async fn all_precede(&self, anchor: &str, candidates: &[String]) -> bool;
    /// The oldest event in that chunk, `None` if it cannot be told.
    async fn oldest_in_chunk(&self) -> Option<String>;
}

/// Whether the unmatched receipts in `receipts` are all *stale*, so the counts
/// beside them are anchored on the active receipt rather than a fallback, and a
/// held increase may be written (issue #507). Two things must both hold:
///
/// 1. **The active receipt's event is in matrix-sdk's in-memory chunk.**
///    `latest_active` is not proof on its own. When `compute_unread_counts`
///    finds no receipt in the chunk it keeps the old `latest_active`, resets,
///    and counts *every* event in the chunk (the fallback #313 guards against);
///    `try_find_stored_receipts` can also seed `latest_active` from the state
///    store with an event that was never loaded. Conversely, when the event
///    *is* in the chunk, `select_best_receipt` always finds it (or a newer
///    receipt) and counts from there. So chunk membership is exactly the
///    "anchored" condition. Checked against matrix-sdk 0.21.0.
/// 2. **Every pending receipt names an event that precedes it**, so none of them
///    can be the real read position.
///
/// Anything unprovable — no active receipt, an evicted or never-loaded anchor,
/// an event axon never stored, a store error — answers `false`, and the caller
/// keeps holding.
async fn pending_receipts_stale(evidence: &impl ReceiptEvidence, receipts: &ReceiptState) -> bool {
    let Some(active) = receipts.active.as_deref() else {
        return false;
    };
    evidence.in_chunk(active).await && evidence.all_precede(active, &receipts.pending).await
}

/// Whether matrix-sdk's counts start at the room's read position, or at a newer
/// one. It counts only the events in memory, and a restart or a limited sync
/// leaves only the newest chunk there. With the read position in an older chunk
/// the counts leave out unread events, so they can fall although nothing was
/// read (issue #1725). See [`pending_receipts_stale`] for why chunk membership
/// decides it.
async fn counted_from_read_position(
    evidence: &impl ReceiptEvidence,
    receipts: &ReceiptState,
) -> bool {
    match receipts.active.as_deref() {
        Some(active) => evidence.in_chunk(active).await,
        None => false,
    }
}

/// What to make of counts that fell below the stored ones.
#[derive(Debug, PartialEq, Eq)]
enum Fall {
    /// matrix-sdk counted from the read position, so the fall is real.
    Counted,
    /// It did not, so its counts leave out unread events. `oldest` is the first
    /// event they do cover.
    NotCounted { oldest: Option<String> },
    /// The counts changed during the check, so another capture follows.
    Outdated,
}

/// `seen` is what the fall was read from, and `now` reads it again.
async fn check_fall(
    evidence: &impl ReceiptEvidence,
    seen: &(UnreadCountsSnapshot, ReceiptState),
    now: impl Fn() -> (UnreadCountsSnapshot, ReceiptState),
) -> Fall {
    let fall = if counted_from_read_position(evidence, &seen.1).await {
        Fall::Counted
    } else {
        Fall::NotCounted {
            oldest: evidence.oldest_in_chunk().await,
        }
    };
    // A chunk loaded since `seen` was read makes both answers wrong for it, and
    // matrix-sdk has recounted by the time the chunk can be seen.
    if now() == *seen {
        fall
    } else {
        Fall::Outdated
    }
}

/// A fall that is being held, as it was when the comparison with matrix-sdk's
/// counts began.
///
/// While `oldest` stays the oldest event in memory, matrix-sdk counts the same
/// events plus the new ones, so what its counts have risen by since is new. Once
/// it is another event, older ones were loaded or unloaded, and the comparison
/// starts again.
///
/// It also starts again when a count falls below `sdk`. On a limited sync
/// matrix-sdk counts first and unloads the older chunks after, without counting
/// again, so `sdk` can cover events older than `oldest`. The next recount leaves
/// them out, and that fall is no more real than the one being held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldFall {
    oldest: Option<String>,
    /// The counts to keep.
    kept: UnreadCountsSnapshot,
    /// matrix-sdk's counts.
    sdk: UnreadCountsSnapshot,
}

impl HeldFall {
    /// The hold that `sdk` falls under: `before`, or a new one if the two cannot
    /// be compared.
    fn next(
        before: Option<Self>,
        oldest: Option<String>,
        cached: UnreadCountsSnapshot,
        sdk: UnreadCountsSnapshot,
        settled: bool,
    ) -> Self {
        let known = match before {
            Some(before) if before.oldest.is_some() && before.oldest == oldest => {
                if !unread_counts_fell(before.sdk, sdk) {
                    return before;
                }
                // `before.sdk` covers at least the events that `sdk` does, apart
                // from new ones, so a count that rose all the same did so by new
                // events.
                before.counts(sdk).max(cached)
            }
            _ => cached,
        };
        Self {
            oldest,
            // Every event counted is newer than the read position, so a count
            // that is above the stored one is a real rise. Beside an unmatched
            // receipt that is not known.
            kept: if settled { known.max(sdk) } else { known },
            sdk,
        }
    }

    /// The room's counts, now that matrix-sdk counts `sdk`.
    fn counts(&self, sdk: UnreadCountsSnapshot) -> UnreadCountsSnapshot {
        let count = |kept: u64, now: u64, then: u64| kept.saturating_add(now).saturating_sub(then);
        UnreadCountsSnapshot::new(
            count(
                self.kept.notification,
                sdk.notification,
                self.sdk.notification,
            ),
            count(self.kept.highlight, sdk.highlight, self.sdk.highlight),
            count(self.kept.messages, sdk.messages, self.sdk.messages),
        )
    }
}

/// Whether nothing holds `room`'s counts any more: its read position is in
/// memory, and every unmatched receipt is stale.
pub(crate) async fn receipts_release(room: &Room, store: &Store, account_id: Uuid) -> bool {
    let (_, receipts) = UnreadCountsSnapshot::from_room(room);
    let evidence = RoomReceiptEvidence {
        room,
        store,
        account_id,
    };
    match receipts.active.as_deref() {
        // With no receipt at all there is no event to load.
        None => receipts.settled(),
        Some(active) if receipts.settled() => evidence.in_chunk(active).await,
        Some(_) => pending_receipts_stale(&evidence, &receipts).await,
    }
}

/// Whether `event_id` is in the part of the room's event cache that matrix-sdk
/// counts over. In-memory only, deliberately: an event that is merely in the
/// event cache's *storage* is not one the counts were computed over.
pub(crate) async fn in_memory(
    cache: &matrix_sdk::event_cache::RoomEventCache,
    event_id: &str,
) -> Result<bool, matrix_sdk::event_cache::EventCacheError> {
    let found = cache
        .rfind_map_event_in_memory_by(|event| {
            (event.event_id().is_some_and(|id| id.as_str() == event_id)).then_some(())
        })
        .await?;
    Ok(found.is_some())
}

/// [`ReceiptEvidence`] for a live room: matrix-sdk's event cache for the chunk,
/// axon's `events` table for the ordering.
struct RoomReceiptEvidence<'a> {
    room: &'a Room,
    store: &'a Store,
    account_id: Uuid,
}

impl RoomReceiptEvidence<'_> {
    /// The room's event cache, if it can be opened.
    async fn cache(&self) -> Option<matrix_sdk::event_cache::RoomEventCache> {
        let room_id = self.room.room_id();
        let account_id = self.account_id;
        let client = self.room.client();
        // `None` only when the client was built with the event cache
        // disabled, which Axon's builders never do. Were it so, this would
        // fire on every check in every room, so it stays at debug.
        let Some(event_cache) = client.event_cache() else {
            tracing::debug!(%account_id, %room_id, "event cache is disabled");
            return None;
        };
        match event_cache.room(room_id).await {
            Ok((cache, _drop_handles)) => Some(cache),
            Err(err) => {
                tracing::warn!(%account_id, %room_id, error = %err, "failed to open room event cache");
                None
            }
        }
    }

    /// `found`, or `None` with a warning if the search failed.
    fn searched<T>(&self, found: Result<T, matrix_sdk::event_cache::EventCacheError>) -> Option<T> {
        found
            .inspect_err(|err| {
                let room_id = self.room.room_id();
                let account_id = self.account_id;
                tracing::warn!(%account_id, %room_id, error = %err, "failed to search room event cache");
            })
            .ok()
    }
}

impl ReceiptEvidence for RoomReceiptEvidence<'_> {
    async fn in_chunk(&self, event_id: &str) -> bool {
        let Some(cache) = self.cache().await else {
            return false;
        };
        self.searched(in_memory(&cache, event_id).await)
            .unwrap_or(false)
    }

    async fn oldest_in_chunk(&self) -> Option<String> {
        let cache = self.cache().await?;
        // The search runs from the newest event to the oldest.
        let mut oldest = None;
        let searched = cache
            .rfind_map_event_in_memory_by(|event| {
                if let Some(id) = event.event_id() {
                    oldest = Some(id.to_string());
                }
                None::<()>
            })
            .await;
        self.searched(searched)?;
        oldest
    }

    async fn all_precede(&self, anchor: &str, candidates: &[String]) -> bool {
        let room_id = self.room.room_id();
        let account_id = self.account_id;
        match self
            .store
            .events_precede(account_id, room_id.as_str(), anchor, candidates)
            .await
        {
            Ok(stale) => stale,
            Err(err) => {
                tracing::warn!(%account_id, %room_id, error = %err, "failed to compare pending read receipts");
                false
            }
        }
    }
}

/// One room's unread counts as matrix-sdk computes them, and the value the
/// watcher's dedup cache holds per room.
///
/// `notification` and `highlight` are the badge counts: they follow the push
/// rules, so a muted room keeps them at zero. `messages` counts unread messages
/// whatever the push rules say, which is what lets a client mark a muted room
/// that has new messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UnreadCountsSnapshot {
    notification: u64,
    highlight: u64,
    messages: u64,
}

impl UnreadCountsSnapshot {
    fn new(notification: u64, highlight: u64, messages: u64) -> Self {
        Self {
            notification,
            highlight,
            messages,
        }
    }

    /// Read a room's current counts, alongside whether matrix-sdk considers its
    /// read-receipt state *settled* — i.e. every receipt it knows about has been
    /// matched to an event in the room's in-memory linked chunk.
    ///
    /// An unmatched receipt lands in `ReadReceipts::pending` (`RoomReadReceipts`
    /// before matrix-sdk 0.19 renamed it), and while one
    /// sits there the counts beside it were computed from a *fallback* anchor:
    /// `select_best_receipt` walks the linked chunk for the most recent event it
    /// can treat as a read position, and when the real receipt's target isn't in
    /// the chunk it settles for an older one, then counts everything after it.
    /// That is how a silent room reports fresh unread notifications (see
    /// [`capture_unread_counts`]).
    ///
    /// Not every unmatched receipt means a fallback anchor, though: a receipt
    /// naming an event *older* than the active one also sits in `pending`
    /// forever once that event has left the chunk (issue #507). The returned
    /// [`ReceiptState`] carries the ids needed to tell the two apart.
    fn from_room(room: &Room) -> (Self, ReceiptState) {
        let read_receipts = room.read_receipts();
        (
            Self::new(
                read_receipts.num_notifications,
                read_receipts.num_mentions,
                read_receipts.num_unread,
            ),
            ReceiptState {
                active: read_receipts
                    .latest_active
                    .as_ref()
                    .map(|r| r.event_id.to_string()),
                pending: read_receipts
                    .pending
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            },
        )
    }

    /// The larger of each count.
    fn max(self, other: Self) -> Self {
        Self::new(
            self.notification.max(other.notification),
            self.highlight.max(other.highlight),
            self.messages.max(other.messages),
        )
    }

    /// The badge counts alone, which is all push routing reads.
    fn pair(self) -> (u64, u64) {
        (self.notification, self.highlight)
    }

    fn clamped(self) -> RoomUnreadCounts {
        RoomUnreadCounts {
            notification_count: saturating_i64(self.notification),
            highlight_count: saturating_i64(self.highlight),
            unread_message_count: saturating_i64(self.messages),
        }
    }

    /// The cache's value for a persisted row. A negative count (never
    /// written by this watcher) reads as zero.
    fn from_persisted(counts: RoomUnreadCounts) -> Self {
        let unsigned = |count: i64| u64::try_from(count).unwrap_or(0);
        Self::new(
            unsigned(counts.notification_count),
            unsigned(counts.highlight_count),
            unsigned(counts.unread_message_count),
        )
    }
}

fn cached_unread_counts_match(
    cached: Option<UnreadCountsSnapshot>,
    snapshot: UnreadCountsSnapshot,
) -> bool {
    cached == Some(snapshot)
}

/// Whether `snapshot` raises either count above what was last captured. An
/// absent cache entry counts as zero, so the very first capture of a nonzero
/// value is an increase — that is the case the phantom-count guard in
/// [`capture_unread_counts`] most needs to catch, since a restart that lost the
/// persisted row arrives here with nothing cached.
fn unread_counts_increased(
    cached: Option<UnreadCountsSnapshot>,
    snapshot: UnreadCountsSnapshot,
) -> bool {
    let cached = cached.unwrap_or_default();
    snapshot.notification > cached.notification || snapshot.highlight > cached.highlight
}

/// Whether `snapshot` raises the unread-message count above what was last
/// captured, with an absent cache entry counting as zero. Kept apart from
/// [`unread_counts_increased`] because [`unread_after`] holds this rise on its
/// own: it must not stop a fall in the badge counts from landing.
fn unread_messages_increased(
    cached: Option<UnreadCountsSnapshot>,
    snapshot: UnreadCountsSnapshot,
) -> bool {
    snapshot.messages > cached.unwrap_or_default().messages
}

/// Whether `snapshot` lowers any count below what was last captured.
fn unread_counts_fell(cached: UnreadCountsSnapshot, snapshot: UnreadCountsSnapshot) -> bool {
    cached.max(snapshot) != snapshot
}

/// Re-derive the explicit subscription set (active-flow rooms ∪ live candidate
/// rooms) and, **only if it changed**, push it to the sliding-sync service (ADR
/// 0040). `set_room_subscriptions` makes the subscription set exactly the rooms
/// it is given, so the loop re-sends the whole union rather than a delta. Under
/// matrix-sdk 0.18 it also cleared and recreated every subscription and
/// cancelled the in-flight request unconditionally, which is why the
/// no-op guard below exists — otherwise the 5-second poll disrupted sync on
/// every tick. 0.19 applies the change as a delta and only cancels when the set
/// actually moved, so the guard is now an optimization rather than the thing
/// keeping sync alive; it stays because skipping the call entirely is still
/// cheaper. The set is bounded by concurrent verifications plus
/// recently-accepted DM invites, never the whole DM list.
async fn maybe_resubscribe_verification_rooms(
    rls: &RoomListService,
    registry: &FlowRegistry,
    rooms: &VerificationRooms,
    account_id: Uuid,
    subscribed: &mut HashSet<OwnedRoomId>,
) {
    let mut desired: HashSet<OwnedRoomId> = active_flow_rooms(registry, account_id)
        .into_iter()
        .collect();
    desired.extend(rooms.live_candidates(account_id));
    if desired == *subscribed {
        return;
    }
    let ids: Vec<OwnedRoomId> = desired.iter().cloned().collect();
    let refs: Vec<&RoomId> = ids.iter().map(AsRef::as_ref).collect();
    rls.set_room_subscriptions(&refs).await;
    tracing::info!(
        %account_id,
        count = refs.len(),
        room_ids = ?ids,
        "updated verification room subscriptions"
    );
    *subscribed = desired;
}

/// Notices when the SDK's offline mode is looping instead of waiting (ADR 0154).
///
/// Offline mode resumes sync as soon as `/versions` answers. When sync itself
/// keeps failing against a homeserver that is reachable, for example while its
/// token endpoint is down, that is at once, and nothing in the SDK slows it: a
/// stub homeserver took about a thousand requests a second. A real outage goes
/// offline once and stays there, so it never reaches the limit.
#[derive(Debug, Default)]
struct OfflineFlaps(std::collections::VecDeque<tokio::time::Instant>);

impl OfflineFlaps {
    /// Record going offline. `true` once the run should end and leave the
    /// retries to the supervisor's backoff.
    fn looping(&mut self, now: tokio::time::Instant) -> bool {
        self.0.push_back(now);
        self.0
            .retain(|at| now.duration_since(*at) < OFFLINE_FLAP_WINDOW);
        self.0.len() >= OFFLINE_FLAP_LIMIT
    }
}

/// Run one account's sync to completion: authenticate, start the sync service,
/// and monitor its state until cancellation (returns `Ok`) or an error/terminal
/// state (returns `Err`, triggering a supervised restart).
#[allow(clippy::too_many_arguments)]
async fn run_account(
    store: &Store,
    config: &SyncConfig,
    account: &Account,
    cancel: &CancellationToken,
    live_tx: &broadcast::Sender<LiveFrame>,
    manager: &ClientManager,
    locks: &IdentityLocks,
    tracker: &TaskTracker,
    verifications: &FlowRegistry,
    verification_rooms: &VerificationRooms,
    index: Option<&IndexHandle>,
    backfill_health: &BackfillHealth,
    sync_health: &SyncHealth,
    push: crate::push::PushIngress,
) -> Result<(), SyncError> {
    // The manager owns client construction + caching (and single-flight with the
    // gateway, which may have connected this account already). A connect failure
    // surfaces as a SyncError so the supervisor's backoff/retry is unchanged.
    let (account_client, notifications) =
        manager.get_or_connect_for_run(account.account_id).await?;
    // Keep the account's store handle for the run so the bridge fallback can resolve rooms from it.
    let client = Client::clone(&account_client);
    let trust_retry = redecrypt::trust::RetryMode::prepare(
        &client,
        account.exclude_insecure_devices,
        account.account_id,
    )
    .await;
    // Every background request below takes a permit from this (ADR 0122).
    let gate = manager.homeserver_gate(&client);
    // Subscribe before sync can make an authenticated request and trigger token
    // refresh. The watcher's initial full snapshot also heals a refresh made by
    // a gateway that lazily connected this client before the supervisor arrived.
    let oauth_session_changes = (account.auth_kind == AccountAuthKind::OAuth)
        .then(|| client.subscribe_to_session_changes());
    // The homeserver ending the session, for every kind of account (ADR 0154).
    let mut session_changes = client.subscribe_to_session_changes();

    // Register event persistence before starting the sync service so no events
    // are missed between SyncService::start() and handler registration.
    let (state_redaction_tx, state_redaction_rx) = tokio::sync::mpsc::channel(32);
    // Owned by this run like the workers below: canceled and joined on exit.
    let room_details =
        crate::room_details::RoomDetailsChanges::new(account.account_id, live_tx.clone());
    let room_details_cancel = cancel.child_token();
    let room_details_handle = tokio::spawn(crate::room_details::run(
        room_details.clone(),
        room_details_cancel.clone(),
    ));
    // Holes that limited responses leave in stored history (ADR 0140). The
    // recorder has its own subscription to the room-update broadcast, taken
    // before the sync service starts, and the ingestion handler below drains
    // it before storing anything, so each hole's row commits before the SDK
    // saves its position past the response. It reads the database clock here,
    // before any response is stored, as its lag boundary of last resort.
    let gap_signal = Arc::new(backfill::gaps::GapSignal::default());
    let gap_recorder = Arc::new(backfill::gaps::GapRecorder::new(
        client.subscribe_to_all_room_updates(),
        backfill::gaps::GapWatcher::new(
            account.account_id,
            store.clone(),
            config.timeline_limit,
            Arc::clone(&gap_signal),
        )
        .await,
    ));
    let live_checkpoint_cancel = cancel.child_token();
    gap_recorder.attach_live_write_checkpoint(&client, live_checkpoint_cancel.clone());
    let persist_ctx = PersistContext {
        ingestion: account_client.for_ingestion(account.account_id),
        store: store.clone(),
        account_id: account.account_id,
        live_tx: live_tx.clone(),
        index: index.cloned(),
        local_user_id: Arc::from(account.user_id.as_str()),
        purge_on_leave: config.purge_on_leave,
        state_redaction_tx,
        room_details: room_details.clone(),
        gaps: Some(Arc::clone(&gap_recorder)),
    };
    // Clone before the handler context takes ownership: the backfill task persists
    // paged events through the same path (M10), reusing this context.
    let backfill_ctx = persist_ctx.clone();
    client.add_event_handler_context(persist_ctx);
    client.add_event_handler(persist_timeline_event);
    // Room state + account data (ADR 0016). These reuse the same PersistContext.
    // The global-account-data handler must not take a `Room` argument — it has no
    // room, and the SDK skips a handler whose `Room` extractor fails.
    client.add_event_handler(persist_room_state_event);
    client.add_event_handler(persist_room_account_data);
    client.add_event_handler(persist_global_account_data);

    // A withheld notice for a session whose rows are already stored as
    // `missing_key` (ADR 0136 decision 2). matrix-sdk does not expose its
    // withheld-info stream, but it dispatches to-device handlers after the
    // crypto store has recorded the code, so the re-decryption queue's next
    // attempt for that session reads it. The handler only queues; `run` drains.
    let (withheld_tx, withheld_rx) = tokio::sync::mpsc::channel(redecrypt::WITHHELD_QUEUE);
    let withheld_account = account.account_id;
    client.add_event_handler(move |raw: Raw<ToDeviceRoomKeyWithheldEvent>| {
        let tx = withheld_tx.clone();
        async move {
            match raw.deserialize_as_unchecked::<serde_json::Value>() {
                Ok(value) => redecrypt::queue_withheld(&tx, withheld_account, &value),
                Err(err) => tracing::debug!(
                    account_id = %withheld_account,
                    error = %err,
                    "unreadable m.room_key.withheld notice; ignored"
                ),
            }
        }
    });

    // Generic ephemeral passthrough (ADR 0056): forward an allowlisted raw
    // ephemeral room event (m.typing, m.receipt, …) straight onto the live-event
    // bus. Axon derives nothing from these and persists nothing, so this is a
    // plain handler, not a child task — no store/index/lifecycle involvement.
    let ephemeral_allowlist: HashSet<String> =
        config.ephemeral_event_types.iter().cloned().collect();
    // `forward_ephemeral_event` is registered only for room-scoped ephemeral
    // events (matrix-sdk's `HandlerKind::EphemeralRoomData`); `m.presence` is
    // account-scoped and dispatches via a structurally separate handler kind
    // this PR does not register, so it can never be forwarded regardless of
    // this allowlist. Warn loudly rather than let it silently no-op.
    if ephemeral_allowlist.contains("m.presence") {
        tracing::warn!(
            account_id = %account.account_id,
            "m.presence is in sync.ephemeral_event_types but presence is account-scoped and \
             never reaches the room-scoped ephemeral handler; it will not be forwarded until \
             presence gets its own handler registration"
        );
    }
    tracing::debug!(
        account_id = %account.account_id,
        allowlist = ?ephemeral_allowlist,
        "resolved ephemeral passthrough allowlist"
    );
    client.add_event_handler_context(EphemeralCtx {
        account_id: account.account_id,
        live_tx: live_tx.clone(),
        allowlist: Arc::new(ephemeral_allowlist),
    });
    client.add_event_handler(forward_ephemeral_event);

    // Interactive SAS verification (M7a PR6): surface peer-initiated requests with
    // no HTTP kickoff. The handler registers the flow and spawns a driver under a
    // child of this account's cancel token, onto the engine tracker, so it shuts
    // down with the account. Outgoing flows (started via the API) are driven by the
    // VerificationEngine directly; both share `verifications`.
    client.add_event_handler_context(VerificationListenerCtx {
        account_id: account.account_id,
        registry: verifications.clone(),
        live_tx: live_tx.clone(),
        tracker: tracker.clone(),
        cancel: cancel.clone(),
        rooms: verification_rooms.clone(),
        handled_room_events: HandledRoomEvents::default(),
    });
    client.add_event_handler(on_incoming_request);
    // Cross-user verification (ADR 0040) arrives as a room message rather than a
    // to-device event; both handlers share the context above.
    client.add_event_handler(on_incoming_room_request);

    // `SyncService::builder` consumes the client; keep a clone for the
    // re-decryption queue and the startup sweep (the client is Arc-backed, so
    // clones are cheap and share one underlying connection + crypto store).
    // Raise the room-list timeline window from the SDK default of 1 (latest
    // event only) so each room archives its last N events. See ADR 0015.
    //
    // `with_offline_mode` makes `State::Offline` reachable: on a sync failure the
    // SDK itself now retries `GET /_matrix/client/versions` (an unbounded loop,
    // ~100ms between attempts — see `SyncService::offline_check`) and resumes
    // syncing on the same client/session once the homeserver answers, instead of
    // surfacing `State::Error` immediately. That leaves this function's own
    // `State::Error`/`Terminated` handling below, and `supervise_account`'s
    // external backoff-restart above it, in place for what offline mode does not
    // absorb: session-level failures reported through a `TerminationReport` (e.g.
    // an explicit `stop()`), and the state stream closing outright. The two are
    // not in tension — offline mode is the fast, cheap path for "homeserver is
    // briefly unreachable"; the outer restart is the fallback for everything else.
    let sync_service = SyncService::builder(client.clone())
        .with_room_list_timeline_limit(config.timeline_limit)
        .with_offline_mode()
        .build()
        .await
        .map_err(sdk_err)?;

    // OAuth refresh durability is part of this account run's supervised
    // lifetime. One writer per run serializes snapshots, and teardown drains it
    // before the cached client can be revoked or replaced. Cancelling the run
    // must not stop the writer directly: teardown first waits for a refresh
    // that is still running. The guard stops it if this run is dropped instead.
    let oauth_session_cancel = CancellationToken::new();
    let _oauth_session_guard = oauth_session_cancel.clone().drop_guard();
    let oauth_session_handle = oauth_session_changes.map(|changes| {
        let store_key = config
            .store_key
            .clone()
            .expect("OAuth client restore requires sync.store_key");
        tokio::spawn(matrix_oauth::watch_session_changes(
            client.clone(),
            store.clone(),
            account.account_id,
            store_key,
            changes,
            oauth_session_cancel.clone(),
        ))
    });
    // SDK summary counts and calculated display names (ADR 0118) are
    // reconciled locally with paced startup/recovery sweeps; this run owns
    // both cancellation and shutdown. Start before sync and the awaited
    // startup UTD sweep: that sweep can wait on backup requests, while
    // membership updates and cached summaries must reconcile independently.
    let member_counts_cancel = cancel.child_token();
    let member_counts_refresh = Arc::new(tokio::sync::Notify::new());
    let member_counts_handle = tokio::spawn(crate::member_counts::watch(
        client.clone(),
        store.clone(),
        account.account_id,
        member_counts_cancel.clone(),
        member_counts_refresh.clone(),
        live_tx.clone(),
        room_details.clone(),
    ));

    let room_identity_cancel = cancel.child_token();
    let room_identity_handle = tokio::spawn(crate::room_identity::watch(
        client.clone(),
        account.account_id,
        manager.room_identity_changes(),
        room_details.clone(),
        gate.clone(),
        room_identity_cancel.clone(),
    ));

    // Room-detail acquisition (ADRs 0126, 0137): two independently paced lanes
    // behind the homeserver gate. Reads reach it through the registration.
    // If its HTTP client cannot initialize, the account runs without it and
    // reads leave every detail unknown.
    let acquisition_cancel = cancel.child_token();
    // Teardown below cancels and joins the worker; the guard also stops it
    // if this run unwinds or returns early.
    let _acquisition_guard = acquisition_cancel.clone().drop_guard();
    let acquisition = match crate::acquisition::Homeserver::new(client.clone(), Arc::clone(&gate)) {
        Ok(homeserver) => {
            let registration = manager
                .room_detail_acquisitions()
                .register(account.account_id, room_details.clone());
            let handles = registration.start(
                homeserver,
                store.clone(),
                room_details.clone(),
                acquisition_cancel.clone(),
            );
            Some((registration, handles))
        }
        Err(error) => {
            tracing::warn!(target: "axon_sync::acquisition", account_id = %account.account_id, error = %error, "room detail acquisition disabled for this run: its HTTP client did not initialize");
            None
        }
    };

    // Subscribe before `start`, so the first response is not missed on the
    // capacity-32 broadcast. This run owns the task: a child token and a join
    // below, the same as the other watchers. The engine tracker must not hold
    // it, or a supervised restart would leak the previous client.
    // The account's push rules (ADR 0145): the view is this client's shared
    // one, so the gateway's writes and this watcher see the same rules.
    // Subscribed before `start` for the same reason as the room updates below.
    let notification_view = notifications.get(&client).await;
    let notification_signals = crate::room_modes::Signals {
        rules: notification_view.subscribe_to_changes(),
        written: notifications.written(),
        rooms: client.room_info_notable_update_receiver(),
    };
    let notification_settings_cancel = cancel.child_token();
    let _notification_settings_guard = notification_settings_cancel.clone().drop_guard();
    let notification_settings_handle = tokio::spawn({
        let client = client.clone();
        let store = store.clone();
        let account_id = account.account_id;
        let live_tx = live_tx.clone();
        let cancel = notification_settings_cancel.clone();
        async move {
            // Reads the store, so it is in the task and sync does not wait.
            let modes =
                crate::room_modes::SdkRoomModes::new(client, notification_view, store, account_id)
                    .await;
            crate::room_modes::watch(notification_signals, modes, account_id, live_tx, cancel)
                .await;
        }
    });

    let room_updates = client.subscribe_to_all_room_updates();
    let room_updates_cancel = cancel.child_token();
    let room_updates_handle = tokio::spawn(crate::push::watch_room_updates(
        room_updates,
        crate::push::RoomWatch {
            account_id: account.account_id,
            own_user_id: account.user_id.clone(),
            push: push.clone(),
            cancel: room_updates_cancel.clone(),
        },
    ));

    // The gap recorder's drain task, beside the ingestion handler that drains
    // it: it empties the broadcast between live events and retries refused
    // rows (ADR 0140).
    let gap_watch_cancel = cancel.child_token();
    let gap_watch_handle = tokio::spawn(backfill::gaps::watch(
        Arc::clone(&gap_recorder),
        client.clone(),
        gap_watch_cancel.clone(),
    ));

    // Supplementary responses only project allowlisted state; they never
    // mutate SDK rooms. See docs/custom-emoji.md for transport isolation and
    // load bounds.
    let supplementary_state_cancel = cancel.child_token();
    let supplementary_state_handle = tokio::spawn(crate::supplementary_state::run(
        client.clone(),
        backfill_ctx.clone(),
        Arc::clone(&gate),
        supplementary_state_cancel.clone(),
    ));
    sync_service.start().await;
    tracing::info!(account_id = %account.account_id, "sync service started");

    // Re-decryption queue: a child token so it ends with this run, and a join
    // handle so we drain it cleanly before returning (or restarting).
    let redecrypt_cancel = cancel.child_token();
    let redecrypt_handle = tokio::spawn({
        let client = account_client.clone();
        let store = store.clone();
        let account_id = account.account_id;
        let cancel = redecrypt_cancel.clone();
        let index = index.cloned();
        let live_tx = live_tx.clone();
        async move {
            let ctx = redecrypt::RedecryptContext {
                store: &store,
                account_id,
                index: index.as_ref(),
                live_tx: &live_tx,
            };
            redecrypt::run(&client, &ctx, &cancel, withheld_rx, trust_retry).await;
        }
    });
    // One sweep now that the service is up and `recover()` (if any) has imported
    // keys: keys already in the crypto store don't fire the arrival stream. By
    // default, each row gets one startup attempt; operators can opt into the
    // legacy every-boot full sweep. Raced against cancellation: a large backlog
    // can take a while (one async decrypt call per row). `sweep_pending_utds`
    // checks `cancel` between rooms and rows so recover/manual timeouts can stop
    // mid-backlog, but a decrypt already in flight is not interruptible — this
    // select still lets a shutdown abandon that await rather than blocking until
    // the call returns (or the engine's hard drain timeout). Safe to abandon
    // mid-row — rows stay `pending` and are retried on the next boot's sweep
    // (or the room-key arrival stream). Spawned, not awaited here: each room's
    // key-backup download waits on the homeserver gate (ADR 0122), which can
    // stay shut for many minutes, and the watchers below must not wait with it.
    // So backfill and the watchers no longer start after it; it runs beside
    // them, as it always ran beside the re-decryption queue spawned above. Both
    // may decrypt the same row: only the sweep downloads from the backup, and
    // `recover_decrypted_event` writes only a row that is still UTD, so the
    // second write (and its search-outbox entry) is a no-op. While the gate is
    // shut the sweep just waits; the gate logs that at warn, and `/v1/status`
    // shows it under `waiting`. It shares the re-decryption queue's token and
    // is drained with it.
    let scope = redecrypt::SweepScope::Startup {
        include_attempted: config.always_redecrypt_utds_on_startup,
        strict_policy: account.exclude_insecure_devices,
    };
    let startup_sweep_handle = tokio::spawn({
        let client = account_client.clone();
        let store = store.clone();
        let account_id = account.account_id;
        let index = index.cloned();
        let live_tx = live_tx.clone();
        let gate = Arc::clone(&gate);
        let cancel = redecrypt_cancel.clone();
        async move {
            let redecrypt_ctx = redecrypt::RedecryptContext {
                store: &store,
                account_id,
                index: index.as_ref(),
                live_tx: &live_tx,
            };
            tokio::select! {
                _ = cancel.cancelled() => {}
                summary = redecrypt::sweep_pending_utds(
                    &client,
                    &redecrypt_ctx,
                    scope,
                    &cancel,
                    redecrypt::BackupSource {
                        gate: &gate,
                        caller: Caller::Background,
                    },
                ) => {
                    if summary.selected > 0 {
                        tracing::info!(
                            account_id = %account_id,
                            selected = summary.selected,
                            attempted = summary.attempted,
                            decrypted = summary.decrypted,
                            still_pending = summary.still_pending,
                            startup_marked = summary.startup_marked,
                            "startup UTD re-decryption sweep completed"
                        );
                    }
                }
            }
        }
    });

    // History backfill (M10): a continuous, throttled background task that pages
    // each joined room's pre-existing history backward through the shared ingestion
    // path. Same child-token + join-handle lifecycle as the re-decryption queue, so
    // it ends with this run and is drained cleanly below. Spawned whatever
    // `sync.backfill_enabled` says, because it also fills the holes the gap
    // watcher records (ADR 0140); with backfill off it pages only those.
    let backfill_cancel = cancel.child_token();
    let backfill_handle = tokio::spawn(backfill::run(
        client.clone(),
        backfill_ctx.clone(),
        BackfillParams::from_config(config),
        backfill_health.clone(),
        Arc::clone(&gate),
        Arc::clone(&gap_signal),
        backfill_cancel.clone(),
    ));

    // Verification watcher (ADRs 0026 and 0136): track the SDK's cross-signing
    // state and the account's own identity. Same child-token + join-handle
    // lifecycle as the re-decryption queue, so it ends with this run and is drained
    // cleanly below rather than leaking across a supervised restart.
    let verify_cancel = cancel.child_token();
    // The watcher's `verified` write is serialized against the lifecycle verbs
    // (recover/logout) by taking this identity's lock — the *same* lock those verbs
    // hold — so a watcher derive can't clobber a concurrent recover's write (ADR
    // 0026, the lost-update race).
    let verify_lock = lock_for(locks, &account.user_id, &account.homeserver_url);
    let verify_handle = tokio::spawn(crate::own_identity::watch(
        client.clone(),
        store.clone(),
        account.account_id,
        verify_lock,
        live_tx.clone(),
        verify_cancel.clone(),
    ));

    let state_redaction_cancel = cancel.child_token();
    let state_redaction_handle = tokio::spawn(crate::state_redaction::watch(
        client.clone(),
        backfill_ctx.clone(),
        state_redaction_rx,
        state_redaction_cancel.clone(),
    ));

    // Sender-trust overlay watcher (M7c): push `sender_trust.violation` frames when
    // a sender's identity enters a verification violation. Same child-token +
    // join-handle lifecycle as the watchers above, so it ends with this run and is
    // drained cleanly below. Read-only (no persisted state), so no identity lock.
    let trust_cancel = cancel.child_token();
    let trust_handle = tokio::spawn(watch_sender_trust(
        client.clone(),
        account.account_id,
        live_tx.clone(),
        trust_cancel.clone(),
    ));

    // SDK-derived unread-counts watcher (issue #313, ADR 0070): capture
    // matrix-sdk's read-receipt-based notification/mention counts into
    // `room_unread_counts` so a fresh client load can show a real count
    // without observing a live event first. Same child-token + join-handle
    // lifecycle as the watchers above.
    let unread_cancel = cancel.child_token();
    let unread_handle = tokio::spawn(watch_unread_counts(
        client.clone(),
        Arc::clone(&gate),
        store.clone(),
        account.account_id,
        live_tx.clone(),
        unread_cancel.clone(),
        push,
    ));

    // Pending-invite watcher (issue #279, ADR 0091): persist
    // `client.invited_rooms()` so `GET /v1/invites` can list rooms that never
    // land in `events`. Same child-token + join-handle lifecycle.
    let invites_cancel = cancel.child_token();
    let invites_handle = tokio::spawn(watch_invites(
        client.clone(),
        store.clone(),
        manager.clone(),
        account.account_id,
        account.user_id.clone(),
        live_tx.clone(),
        verification_rooms.clone(),
        invites_cancel.clone(),
    ));

    // Cross-user verification room delivery (ADR 0040): register this run's
    // resubscribe waker, and poll to expire candidates. The sliding-sync
    // selective window (rank 0..=19) delivers no timeline events to a DM outside
    // it, so a verification request in such a room never reaches the handlers; the
    // explicit subscription (active-flow rooms ∪ candidate rooms) forces delivery.
    let rls = sync_service.room_list_service();
    let (verification_room_run_id, mut sub_rx) = verification_rooms.register(account.account_id);
    let mut subscribed: HashSet<OwnedRoomId> = HashSet::new();
    let mut verification_poll = tokio::time::interval(VERIFICATION_POLL);
    verification_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut state = sync_service.state();
    // Whether the last state we saw was `Offline`, so a return to `Running`/`Idle`
    // logs a matching "back online" line rather than silently clearing the flag
    // (see the M10-style `/v1/status` sync-health surface this feeds).
    let mut was_offline = false;
    let mut offline_flaps = OfflineFlaps::default();

    // ADR 0030 (issue #241): the room-list service's own state is more granular
    // than `SyncService::State` above — `Running` there means "the underlying
    // syncs are started", not "a sync has completed" (it's set synchronously
    // inside `SyncService::start`, before any sync round-trip). The room-list
    // state machine only reaches its own `Running` after `Init` -> `SettingUp`
    // -> `Running`, i.e. after at least one full sliding-sync round trip — the
    // closest signal this SDK version exposes for "the first sync cycle
    // completed", which is what unblocks `room.send()` for encrypted rooms.
    // One-shot per run: once seen, stop polling (the `if !sync_ready` guard
    // disables this branch entirely rather than leaving it a no-op forever).
    //
    // `Subscriber::subscribe` (which `rls.state()` calls) only resolves
    // `.next()` for a version strictly newer than the one observed at
    // subscribe time — it does not replay the current value. The room list
    // can already have reached `Running` by the time we get here (redecrypt
    // sweep + three `tokio::spawn` calls sit between `sync_service.start()`
    // above and this line), in which case `.next()` would wait for a *further*
    // transition that may never come, leaving the account stuck reporting
    // `"syncing"` forever. So check the already-observed current value first.
    let mut rls_state = rls.state();
    let mut sync_ready = matches!(rls_state.get(), RoomListState::Running);

    // Emits an `account.sync_state` WS frame (best-effort — no receivers is
    // fine) for a label transition returned by a `sync_health` call below.
    let emit_sync_state = |sync_state: &'static str| {
        let _ = live_tx.send(
            SyncStateFrame {
                account_id: account.account_id,
                sync_state,
            }
            .into(),
        );
    };

    if sync_ready {
        if let Some(sync_state) = sync_health.mark_ready(account.account_id) {
            emit_sync_state(sync_state);
            tracing::info!(account_id = %account.account_id, "first sync cycle complete; account ready");
        }
    }

    let mut session_refused = false;
    let result = loop {
        tokio::select! {
            _ = cancel.cancelled() => break Ok(()),
            // The homeserver refused the session. The SDK would keep trying
            // it, several times a second for an OAuth account: offline mode
            // takes a refused token refresh for a lost connection. So the run
            // ends here whether or not the refusal is confirmed below
            // (ADR 0154).
            () = session_rejection::refused(&mut session_changes) => {
                session_refused = true;
                break Err(SyncError::Sdk("the homeserver refused the session".into()));
            }
            // A flow started/accepted or a candidate was added: recompute the set.
            _ = sub_rx.recv() => {
                maybe_resubscribe_verification_rooms(
                    &rls, verifications, verification_rooms, account.account_id, &mut subscribed,
                ).await;
            }
            // Periodically expire stale candidates from the subscription set.
            _ = verification_poll.tick() => {
                maybe_resubscribe_verification_rooms(
                    &rls, verifications, verification_rooms, account.account_id, &mut subscribed,
                ).await;
            }
            next = rls_state.next(), if !sync_ready => {
                if matches!(next, Some(RoomListState::Running)) {
                    sync_ready = true;
                    if let Some(sync_state) = sync_health.mark_ready(account.account_id) {
                        emit_sync_state(sync_state);
                        tracing::info!(account_id = %account.account_id, "first sync cycle complete; account ready");
                    }
                }
            }
            next = state.next() => match &next {
                Some(s @ State::Offline) => {
                    if let Some(sync_state) = sync_health.set(account.account_id, s) {
                        emit_sync_state(sync_state);
                    }
                    if !was_offline {
                        was_offline = true;
                        tracing::warn!(account_id = %account.account_id, "sync service went offline");
                        if offline_flaps.looping(tokio::time::Instant::now()) {
                            break Err(SyncError::Sdk(
                                "sync keeps failing although the homeserver is reachable".into(),
                            ));
                        }
                    }
                    continue;
                }
                Some(s @ (State::Running | State::Idle)) => {
                    if let Some(sync_state) = sync_health.set(account.account_id, s) {
                        emit_sync_state(sync_state);
                    }
                    if was_offline {
                        was_offline = false;
                        member_counts_refresh.notify_one();
                        tracing::info!(account_id = %account.account_id, "sync service back online");
                    }
                    continue;
                }
                Some(s @ State::Error(err)) => {
                    if let Some(sync_state) = sync_health.set(account.account_id, s) {
                        emit_sync_state(sync_state);
                    }
                    break Err(SyncError::Sdk(format!("sync service error: {err}")));
                }
                Some(s @ State::Terminated) => {
                    if let Some(sync_state) = sync_health.set(account.account_id, s) {
                        emit_sync_state(sync_state);
                    }
                    break Err(SyncError::Sdk("sync service terminated".into()));
                }
                // The state stream ended; treat as a terminal condition.
                None => break Err(SyncError::Sdk("sync service state stream closed".into())),
            },
        }
    };
    // The sync service can report the same refusal first, as its own error.
    session_refused |= result.is_err() && session_rejection::already_refused(&mut session_changes);
    verification_rooms.unregister(account.account_id, verification_room_run_id);

    supplementary_state_cancel.cancel();
    if let Err(err) = supplementary_state_handle.await {
        tracing::warn!(account_id = %account.account_id, error = %err, "supplementary state worker did not shut down cleanly");
    }
    member_counts_cancel.cancel();
    if let Err(err) = member_counts_handle.await {
        tracing::warn!(account_id = %account.account_id, error = %err, "member count worker did not shut down cleanly");
    }

    acquisition_cancel.cancel();
    if let Some((registration, handles)) = acquisition {
        for handle in handles {
            if let Err(err) = handle.await {
                tracing::warn!(account_id = %account.account_id, error = %err, "room detail acquisition worker did not shut down cleanly");
            }
        }
        drop(registration);
    }

    state_redaction_cancel.cancel();
    if let Err(err) = state_redaction_handle.await {
        tracing::warn!(account_id = %account.account_id, error = %err, "state redaction worker did not shut down cleanly");
    }
    room_identity_cancel.cancel();
    if let Err(err) = room_identity_handle.await {
        tracing::warn!(account_id = %account.account_id, error = %err, "room identity watcher did not shut down cleanly");
    }
    // After every producer above has stopped, so their last changes go out.
    room_details_cancel.cancel();
    if let Err(err) = room_details_handle.await {
        tracing::warn!(account_id = %account.account_id, error = %err, "room details notifier did not shut down cleanly");
    }

    // Always drain the service so its SQLite store flushes before we drop it,
    // then stop and join the re-decryption queue so it doesn't outlive this run
    // (which would leak a task or duplicate one across a supervised restart).
    live_checkpoint_cancel.cancel();
    sync_service.stop().await;
    redecrypt_cancel.cancel();
    if let Err(err) = redecrypt_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "re-decryption task did not shut down cleanly"
        );
    }
    if let Err(err) = startup_sweep_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "startup re-decryption sweep did not shut down cleanly"
        );
    }
    backfill_cancel.cancel();
    if let Err(err) = backfill_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "backfill task did not shut down cleanly"
        );
    }
    verify_cancel.cancel();
    if let Err(err) = verify_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "verification watcher did not shut down cleanly"
        );
    }
    trust_cancel.cancel();
    if let Err(err) = trust_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "sender-trust watcher did not shut down cleanly"
        );
    }
    gap_watch_cancel.cancel();
    if let Err(err) = gap_watch_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "gap watcher did not shut down cleanly"
        );
    }
    notification_settings_cancel.cancel();
    if let Err(err) = notification_settings_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "notification-settings watcher did not shut down cleanly"
        );
    }
    room_updates_cancel.cancel();
    if let Err(err) = room_updates_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "push room-update watcher did not shut down cleanly"
        );
    }
    unread_cancel.cancel();
    if let Err(err) = unread_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "unread-counts watcher did not shut down cleanly"
        );
    }
    invites_cancel.cancel();
    if let Err(err) = invites_handle.await {
        tracing::warn!(
            account_id = %account.account_id,
            error = %err,
            "invites watcher did not shut down cleanly"
        );
    }

    // Cancel any in-flight SAS verification drivers for this account and wait for
    // them to exit: they hold the SDK client this run is tearing down (or
    // rebuilding) — and with it, the crypto store's whole connection pool — so they
    // must not survive it (GH #242). (Incoming drivers run under this account's
    // token; API-started ones under the engine token, so neither is reliably
    // reached by token cascade on a single-account stop — this sweep covers both.)
    cancel_account_flows(verifications, account.account_id).await;

    // Nothing else of this run makes requests now. The OAuth session writer
    // stops last, because the confirmation may refresh the token.
    let session_ended =
        session_refused && session_rejection::confirm(&client, account.account_id, cancel).await;
    if oauth_session_handle.is_some() {
        matrix_oauth::finish_refresh(&client, account.account_id, cancel).await;
    }
    oauth_session_cancel.cancel();
    if let Some(handle) = oauth_session_handle {
        if let Err(err) = handle.await {
            tracing::warn!(
                account_id = %account.account_id,
                error = %err,
                "OAuth session watcher did not shut down cleanly"
            );
        }
    }

    if session_ended {
        return Err(SyncError::SessionRejected);
    }
    result
}

/// Watch for sender identity changes and surface verification-violation
/// *transitions* as live `sender_trust.violation` overlay frames (M7c). The
/// per-event `sender_trust` snapshot the read API returns is immutable (what
/// Matrix's evidence said when the event arrived); a *current* identity can later
/// enter — or leave — a violation (the sender's cross-signing key changed). This
/// watcher pushes that fact so a client re-evaluates the affected sender — it
/// names the `user_id`, not per-event diffs; the verification bundle / timeline
/// re-read is the source of truth.
///
/// Binds [`follow_sender_trust`] to the SDK: the subscription is the SDK's
/// `user_identities_stream`, reduced to `(user_id, in_violation)` pairs, and the
/// post-gap recheck reads the stored identity. Runs until `cancel` fires; never
/// persists anything (the snapshot is the durable record).
async fn watch_sender_trust(
    client: Client,
    account_id: Uuid,
    live_tx: broadcast::Sender<LiveFrame>,
    cancel: CancellationToken,
) {
    use futures_util::StreamExt;

    let client = &client;
    let subscribe = || async move {
        let stream = client.encryption().user_identities_stream().await?;
        Ok::<_, matrix_sdk::Error>(stream.map(|updates| {
            updates
                .new
                .values()
                .chain(updates.changed.values())
                .map(|identity| {
                    (
                        identity.user_id().to_owned(),
                        identity.has_verification_violation(),
                    )
                })
                .collect::<Vec<_>>()
        }))
    };
    // A local crypto-store read (no `/keys/query`). A missing identity is no
    // evidence either way, so it reads as unknown, not clear.
    let in_violation_now = |user_id: OwnedUserId| async move {
        let identity = client.encryption().get_user_identity(&user_id).await?;
        Ok::<_, matrix_sdk::Error>(identity.map(|identity| identity.has_verification_violation()))
    };
    follow_sender_trust(account_id, &live_tx, &cancel, subscribe, in_violation_now).await;
}

/// Follow identity changes from `subscribe` and emit a `sender_trust.violation`
/// frame on each violation *transition* (issue #58).
///
/// Tracks which senders it has reported as in-violation, so it emits exactly on a
/// change: a frame with `verification_violation: true` when a sender enters a
/// violation and one with `false` when it clears — the latter is what lets a
/// client un-badge from the live stream alone.
///
/// A failed subscription, or a stream that ends, pauses the overlay rather than
/// ending it: the watcher resubscribes after the supervisor's backoff
/// ([`BACKOFF_START`] doubling to [`BACKOFF_MAX`]) until `cancel` fires. The
/// backoff resets only after a stream stayed up for [`BACKOFF_MAX`], so a
/// stream that keeps ending soon after it starts cannot spin, whether or not
/// it delivered anything. On each resubscribe it rechecks every sender it has
/// reported in-violation with `in_violation_now` and emits the clear for any
/// that cleared during the gap (guardrail 5: reconcile absence, not just
/// presence). `Ok(None)` means the identity is not in the store; that is no
/// evidence of a clear, so the sender keeps the last report, as on an error.
/// A sender who *entered* a violation during the gap is missed until their
/// identity next changes (issue #890) — the stream has no replay, and the
/// verification bundle still reports current trust on demand.
async fn follow_sender_trust<Sub, SubFut, Changes, SubErr, Check, CheckFut, CheckErr>(
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    cancel: &CancellationToken,
    mut subscribe: Sub,
    mut in_violation_now: Check,
) where
    Sub: FnMut() -> SubFut,
    SubFut: std::future::Future<Output = Result<Changes, SubErr>>,
    Changes: futures_util::Stream<Item = Vec<(OwnedUserId, bool)>>,
    SubErr: std::fmt::Display,
    Check: FnMut(OwnedUserId) -> CheckFut,
    CheckFut: std::future::Future<Output = Result<Option<bool>, CheckErr>>,
    CheckErr: std::fmt::Display,
{
    use futures_util::{pin_mut, StreamExt};

    // Senders we've reported as in-violation, so we emit only on a transition (and
    // a clear emits a single `false` frame rather than going silent). Kept across
    // resubscribes so a clear seen after a gap still emits.
    let mut in_violation: HashSet<OwnedUserId> = HashSet::new();
    let mut backoff = BACKOFF_START;
    let mut paused = false;
    loop {
        let subscribed = tokio::select! {
            _ = cancel.cancelled() => return,
            subscribed = subscribe() => subscribed,
        };
        match subscribed {
            Err(err) => {
                tracing::warn!(%account_id, error = %err, retry_secs = backoff.as_secs(), "could not subscribe to identity changes; sender-trust overlay paused, retrying");
            }
            Ok(changes) => {
                if paused {
                    tracing::info!(%account_id, rechecking = in_violation.len(), "sender-trust overlay resumed");
                }
                // Recheck only after subscribing, so a change racing the recheck
                // still arrives on the stream; the transition test drops the
                // duplicate.
                let reported: Vec<OwnedUserId> = in_violation.iter().cloned().collect();
                for user_id in reported {
                    let now = tokio::select! {
                        _ = cancel.cancelled() => return,
                        now = in_violation_now(user_id.clone()) => now,
                    };
                    match now {
                        Ok(Some(true)) => {}
                        Ok(None) => {
                            tracing::debug!(%account_id, %user_id, "sender identity not in the crypto store after resubscribing; keeping the last report");
                        }
                        Ok(Some(false)) => report_sender_trust(
                            account_id,
                            live_tx,
                            &mut in_violation,
                            user_id,
                            false,
                        ),
                        Err(err) => {
                            tracing::warn!(%account_id, %user_id, error = %err, "could not recheck sender trust after resubscribing; keeping the last report");
                        }
                    }
                }
                pin_mut!(changes);
                let subscribed_at = tokio::time::Instant::now();
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        next = changes.next() => match next {
                            Some(batch) => {
                                for (user_id, violation) in batch {
                                    report_sender_trust(
                                        account_id,
                                        live_tx,
                                        &mut in_violation,
                                        user_id,
                                        violation,
                                    );
                                }
                            }
                            None => break,
                        },
                    }
                }
                if subscribed_at.elapsed() >= BACKOFF_MAX {
                    backoff = BACKOFF_START;
                }
                tracing::warn!(%account_id, retry_secs = backoff.as_secs(), "identity change stream ended; sender-trust overlay paused, resubscribing");
            }
        }
        paused = true;
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

/// Record `user_id`'s violation state and emit a `sender_trust.violation` frame
/// if it changed. `insert`/`remove` return whether the set actually changed —
/// the transition test, so an unrelated identity change for a sender whose
/// violation state is unchanged emits nothing.
fn report_sender_trust(
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    in_violation: &mut HashSet<OwnedUserId>,
    user_id: OwnedUserId,
    violation: bool,
) {
    let changed = if violation {
        in_violation.insert(user_id.clone())
    } else {
        in_violation.remove(&user_id)
    };
    if changed {
        tracing::debug!(%account_id, %user_id, verification_violation = violation, "sender trust changed");
        let _ = live_tx.send(LiveFrame::SenderTrustChanged(SenderTrustFrame {
            account_id,
            user_id: user_id.as_str().to_owned(),
            verification_violation: violation,
        }));
    }
}

#[cfg(test)]
mod sender_trust_watch_tests {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axon_core::LiveFrame;
    use futures_util::stream::{self, StreamExt};
    use matrix_sdk::ruma::{user_id, OwnedUserId};
    use tokio::sync::broadcast;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{follow_sender_trust, BACKOFF_MAX, BACKOFF_START};

    /// One scripted answer from the fake subscription.
    enum Attempt {
        Fail,
        /// Deliver these batches, then end the stream.
        Deliver(Vec<Vec<(OwnedUserId, bool)>>),
        /// Deliver these batches, then end the stream this long after it started.
        DeliverThenEndAfter(Vec<Vec<(OwnedUserId, bool)>>, Duration),
    }

    /// The post-gap recheck's answer for a sender. A sender with no entry has
    /// cleared.
    #[derive(Clone, Copy)]
    enum Recheck {
        Still,
        /// The identity is not in the crypto store.
        Unknown,
        /// The store read never returns.
        Hang,
    }

    fn alice() -> OwnedUserId {
        user_id!("@alice:example.org").to_owned()
    }

    fn bob() -> OwnedUserId {
        user_id!("@bob:example.org").to_owned()
    }

    fn carol() -> OwnedUserId {
        user_id!("@carol:example.org").to_owned()
    }

    /// A running watcher and what a test observes of it.
    struct Watcher {
        frames: broadcast::Receiver<LiveFrame>,
        cancel: CancellationToken,
        /// When each subscribe call happened.
        attempts: Arc<Mutex<Vec<Instant>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Watcher {
        fn attempts(&self) -> Vec<Instant> {
            self.attempts.lock().unwrap().clone()
        }

        /// The next frame. Paused time jumps straight to this deadline once the
        /// watcher is idle, so a frame that never comes fails instead of hanging.
        async fn next_frame(&mut self) -> (String, bool) {
            let frame = tokio::time::timeout(Duration::from_secs(3600), self.frames.recv())
                .await
                .expect("no frame before the watcher went idle");
            match frame.expect("frame") {
                LiveFrame::SenderTrustChanged(frame) => {
                    (frame.user_id, frame.verification_violation)
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }

        /// Cancel, wait for the task, and assert no frame is left unread. A
        /// watcher that ignores the cancel fails the timeout instead of hanging.
        async fn stop(mut self) {
            self.cancel.cancel();
            tokio::time::timeout(Duration::from_secs(3600), &mut self.task)
                .await
                .expect("the watcher ignored the cancel")
                .unwrap();
            assert!(matches!(
                self.frames.try_recv(),
                Err(broadcast::error::TryRecvError::Closed)
            ));
        }
    }

    /// Run the watcher against `script`, then a stream that never ends, with
    /// `rechecks` answering the post-gap recheck.
    fn spawn_watcher(script: Vec<Attempt>, rechecks: HashMap<OwnedUserId, Recheck>) -> Watcher {
        let (live_tx, live_rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let mut script = VecDeque::from(script);
        let subscribe = {
            let attempts = attempts.clone();
            move || {
                attempts.lock().unwrap().push(Instant::now());
                let attempt = script.pop_front();
                async move {
                    match attempt {
                        Some(Attempt::Fail) => Err("no olm machine"),
                        Some(Attempt::Deliver(batches)) => Ok(stream::iter(batches).boxed()),
                        Some(Attempt::DeliverThenEndAfter(batches, lifetime)) => {
                            let end = stream::once(tokio::time::sleep(lifetime))
                                .filter_map(|()| async { None });
                            Ok(stream::iter(batches).chain(end).boxed())
                        }
                        None => Ok(stream::pending().boxed()),
                    }
                }
            }
        };
        let in_violation_now = move |user_id: OwnedUserId| {
            let answer = rechecks.get(&user_id).copied();
            async move {
                match answer {
                    None => Ok::<_, &str>(Some(false)),
                    Some(Recheck::Still) => Ok(Some(true)),
                    Some(Recheck::Unknown) => Ok(None),
                    Some(Recheck::Hang) => std::future::pending().await,
                }
            }
        };
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                follow_sender_trust(Uuid::nil(), &live_tx, &cancel, subscribe, in_violation_now)
                    .await;
            }
        });
        Watcher {
            frames: live_rx,
            cancel,
            attempts,
            task,
        }
    }

    /// The bug in issue #58: a failed subscription used to end the watcher for
    /// the run. It now retries, and the overlay works once it subscribes.
    #[tokio::test(start_paused = true)]
    async fn retries_a_failed_subscription() {
        let mut watcher = spawn_watcher(
            vec![
                Attempt::Fail,
                Attempt::Fail,
                Attempt::Deliver(vec![vec![(alice(), true)]]),
            ],
            HashMap::new(),
        );

        assert_eq!(watcher.next_frame().await, (alice().to_string(), true));
        let attempts = watcher.attempts();
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[1] - attempts[0], BACKOFF_START);
        assert_eq!(attempts[2] - attempts[1], BACKOFF_START * 2);

        watcher.stop().await;
    }

    /// A stream that ends is resubscribed, and a sender reported in-violation
    /// who cleared during the gap gets the `false` frame the stream never sent.
    /// One still in violation is not re-reported, and one whose identity is no
    /// longer in the store keeps the last report rather than being un-badged.
    #[tokio::test(start_paused = true)]
    async fn resubscribes_and_clears_senders_that_cleared_during_the_gap() {
        let mut watcher = spawn_watcher(
            vec![Attempt::Deliver(vec![vec![
                (alice(), true),
                (bob(), true),
                (carol(), true),
            ]])],
            HashMap::from([(bob(), Recheck::Still), (carol(), Recheck::Unknown)]),
        );

        assert_eq!(watcher.next_frame().await, (alice().to_string(), true));
        assert_eq!(watcher.next_frame().await, (bob().to_string(), true));
        assert_eq!(watcher.next_frame().await, (carol().to_string(), true));
        assert_eq!(watcher.next_frame().await, (alice().to_string(), false));
        assert_eq!(watcher.attempts().len(), 2);

        // Bob is still in violation and Carol is unknown, so `stop` finds no
        // further frame.
        watcher.stop().await;
    }

    /// Repeated identical state emits once, and a stream that delivered but
    /// ended at once does not reset the backoff.
    #[tokio::test(start_paused = true)]
    async fn emits_transitions_only_and_keeps_backing_off_after_a_short_stream() {
        let mut watcher = spawn_watcher(
            vec![
                Attempt::Fail,
                Attempt::Fail,
                Attempt::Deliver(vec![vec![(alice(), true)], vec![(alice(), true)]]),
            ],
            HashMap::from([(alice(), Recheck::Still)]),
        );

        assert_eq!(watcher.next_frame().await, (alice().to_string(), true));
        // Let the stream end and the watcher resubscribe to the pending stream.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let attempts = watcher.attempts();
        assert_eq!(attempts.len(), 4);
        assert_eq!(attempts[3] - attempts[2], BACKOFF_START * 4);

        // Alice is still in violation, so neither the repeat nor the recheck
        // emitted: `stop` finds no further frame.
        watcher.stop().await;
    }

    /// A stream that stayed up for `BACKOFF_MAX` resets the backoff, even if
    /// it delivered nothing.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_stayed_up_resets_the_backoff() {
        let watcher = spawn_watcher(
            vec![
                Attempt::Fail,
                Attempt::Fail,
                Attempt::DeliverThenEndAfter(Vec::new(), BACKOFF_MAX),
            ],
            HashMap::new(),
        );

        tokio::time::sleep(Duration::from_secs(600)).await;
        let attempts = watcher.attempts();
        assert_eq!(attempts.len(), 4);
        assert_eq!(attempts[3] - attempts[2], BACKOFF_MAX + BACKOFF_START);

        watcher.stop().await;
    }

    /// Streams that keep ending soon after they start back off to the cap
    /// instead of resubscribing in a tight loop, whether or not they delivered.
    #[tokio::test(start_paused = true)]
    async fn backs_off_while_streams_end_soon_after_starting() {
        let script = (0..10)
            .map(|i| match i % 3 {
                0 => Attempt::Deliver(Vec::new()),
                1 => Attempt::Deliver(vec![vec![(alice(), false)]]),
                _ => Attempt::DeliverThenEndAfter(Vec::new(), BACKOFF_MAX / 2),
            })
            .collect();
        let watcher = spawn_watcher(script, HashMap::new());

        tokio::time::sleep(Duration::from_secs(600)).await;
        let attempts = watcher.attempts();
        let gaps: Vec<Duration> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
        // Every third stream stays up for 30 s before ending, on top of its
        // backoff.
        assert_eq!(gaps[..4], [1, 2, 34, 8].map(Duration::from_secs));
        assert!(gaps.contains(&BACKOFF_MAX));

        watcher.stop().await;
    }

    /// Cancellation ends the watcher while it waits out a backoff.
    #[tokio::test(start_paused = true)]
    async fn cancel_ends_the_backoff_wait() {
        let script = (0..10).map(|_| Attempt::Fail).collect();
        let watcher = spawn_watcher(script, HashMap::new());

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(watcher.attempts().len(), 2);
        let started = Instant::now();
        watcher.stop().await;
        // Paused time advances only when every task waits on a timer, so a
        // watcher that sat out its remaining backoff would show here.
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// Cancellation ends the watcher while a post-gap recheck is stuck on a
    /// store read.
    #[tokio::test(start_paused = true)]
    async fn cancel_ends_a_stuck_recheck() {
        let mut watcher = spawn_watcher(
            vec![Attempt::Deliver(vec![vec![(alice(), true)]])],
            HashMap::from([(alice(), Recheck::Hang)]),
        );

        assert_eq!(watcher.next_frame().await, (alice().to_string(), true));
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(watcher.attempts().len(), 2, "the recheck has started");
        watcher.stop().await;
    }
}

/// The counts a capture should treat as `after`.
///
/// `Held` means a change was not persisted because matrix-sdk did not count from
/// the room's read position: a badge-count increase beside an unmatched receipt,
/// or a decrease while that position is not in memory. `cached` is the value
/// already stored, when there is one. `Ready` is the value
/// [`capture_unread_counts`] would write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnreadAfter {
    NotJoined,
    Held {
        cached: Option<UnreadCountsSnapshot>,
    },
    Ready {
        counts: UnreadCountsSnapshot,
    },
}

/// The unread counts the watcher would persist for `room` right now.
///
/// This does not write counts. A not-joined room is [`UnreadAfter::NotJoined`].
/// [`capture_unread_counts`] is the only caller, and it publishes a count
/// only for [`UnreadAfter::Ready`]. A held increase is not a push observation.
///
/// The unmatched-receipt hold covers the unread-message count too, since
/// matrix-sdk counts it from the same fallback anchor as the badge counts. A
/// rise in it alone is held by keeping the cached message count, not by
/// holding the whole capture, so a badge count that falls in the same capture
/// still lands. Either way the room is queued on `held`, whose worker loads the
/// events its receipts name, so that the hold ends.
///
/// A fall is held too while the read position is not in memory, because the
/// counts then leave out the unread events that are not either (issue #1725).
/// The same worker loads them back, and matrix-sdk recounts. Until then, and that
/// can be long if they cannot be loaded, new messages still raise the counts: see
/// [`HeldFall`]. A read that names an event in memory, as reading to the end of a
/// room does, is never held.
pub(crate) async fn unread_after(
    room: &Room,
    store: &Store,
    account_id: Uuid,
    cached: Option<UnreadCountsSnapshot>,
    gone_upstream: bool,
    held: &HeldRooms,
) -> UnreadAfter {
    if room.state() != RoomState::Joined {
        held.fall_ended(room.room_id());
        return UnreadAfter::NotJoined;
    }
    let (sdk_snapshot, receipts) = UnreadCountsSnapshot::from_room(room);
    let room_id = room.room_id();
    let suppression = unread_suppression_reason(gone_upstream, room.is_tombstoned());
    let snapshot = if suppression.is_some() {
        UnreadCountsSnapshot::default()
    } else {
        sdk_snapshot
    };
    if suppression.is_some() && cached != Some(snapshot) {
        tracing::debug!(
            %account_id,
            %room_id,
            sdk_notification_count = sdk_snapshot.notification,
            reason = suppression.unwrap_or("room is absent upstream"),
            "pinning unread counts to zero"
        );
    }
    let evidence = RoomReceiptEvidence {
        room,
        store,
        account_id,
    };
    if let Some(cached) = cached
        .filter(|_| suppression.is_none())
        .filter(|cached| unread_counts_fell(*cached, snapshot))
    {
        let seen = (sdk_snapshot, receipts.clone());
        let fall = check_fall(&evidence, &seen, || UnreadCountsSnapshot::from_room(room)).await;
        if fall != Fall::Counted {
            tracing::debug!(
                %account_id,
                %room_id,
                notification_count = snapshot.notification,
                highlight_count = snapshot.highlight,
                unread_message_count = snapshot.messages,
                ?cached,
                active = ?receipts.active,
                pending = ?receipts.pending,
                ?fall,
                "holding unread-count decrease: matrix-sdk did not count from the room's read position"
            );
        }
        match fall {
            Fall::Counted => {}
            Fall::Outdated => {
                return UnreadAfter::Held {
                    cached: Some(cached),
                }
            }
            Fall::NotCounted { oldest } => {
                held.hold(room_id, &receipts.named());
                let counts = held.keep(room_id, |before| {
                    HeldFall::next(before, oldest, cached, snapshot, receipts.settled())
                });
                return UnreadAfter::Ready {
                    counts: counts.counts(snapshot),
                };
            }
        }
    }
    held.fall_ended(room_id);
    let badge_rise = unread_counts_increased(cached, snapshot);
    let message_rise = unread_messages_increased(cached, snapshot);
    if suppression.is_none() && !receipts.settled() && (badge_rise || message_rise) {
        if !pending_receipts_stale(&evidence, &receipts).await {
            tracing::debug!(
                %account_id,
                %room_id,
                notification_count = snapshot.notification,
                highlight_count = snapshot.highlight,
                unread_message_count = snapshot.messages,
                pending = ?receipts.pending,
                "holding unread-count increase: matrix-sdk has unmatched read receipts for this room"
            );
            // With the read position in memory only the unmatched receipts are
            // left to look for. Without it they cannot be proved stale, so it is
            // wanted too, even if they have been given up on.
            let wanted = if counted_from_read_position(&evidence, &receipts).await {
                receipts.pending
            } else {
                receipts.named()
            };
            held.hold(room_id, &wanted);
            return hold_unread_increase(cached, snapshot);
        }
        // A badge release is rare and worth seeing at the default level. A
        // message-only release happens on every new message in a muted room
        // whose receipts are unsettled, so it stays at debug.
        if badge_rise {
            tracing::info!(
                %account_id,
                %room_id,
                notification_count = snapshot.notification,
                unread_message_count = snapshot.messages,
                active = ?receipts.active,
                pending = ?receipts.pending,
                "releasing unread-count increase: every unmatched read receipt precedes the active one"
            );
        } else {
            tracing::debug!(
                %account_id,
                %room_id,
                unread_message_count = snapshot.messages,
                active = ?receipts.active,
                pending = ?receipts.pending,
                "releasing unread-message increase: every unmatched read receipt precedes the active one"
            );
        }
    }
    UnreadAfter::Ready { counts: snapshot }
}

/// What [`unread_after`] returns when it holds an increase under unmatched
/// receipts. A badge-count rise holds the whole capture. A rise in the
/// unread-message count alone keeps the cached message count and lets the
/// rest of `snapshot` through, so a badge count that fell in the same capture
/// still lands.
fn hold_unread_increase(
    cached: Option<UnreadCountsSnapshot>,
    mut snapshot: UnreadCountsSnapshot,
) -> UnreadAfter {
    if unread_counts_increased(cached, snapshot) {
        return UnreadAfter::Held { cached };
    }
    snapshot.messages = cached.unwrap_or_default().messages;
    UnreadAfter::Ready { counts: snapshot }
}

/// Capture `room`'s current SDK-derived unread counts and persist them if
/// they differ from the last value this watcher wrote (issue #313, ADR 0070).
/// `last` is the watcher's own in-memory cache of what it has already
/// persisted this run — not a re-read of the store — so a room whose counts
/// haven't moved since the last capture is a no-op. Skips rooms that aren't
/// currently joined (an invite/left room has no meaningful unread count here).
///
/// A persist failure is logged and `last` is left unchanged, so the next
/// observation for this room (the next notable update, or the periodic
/// re-sweep) retries rather than silently giving up. The lock over `last` is
/// never held across the `.await` below, so concurrent captures for
/// *different* rooms (see [`sweep_unread_counts`]) never block each other on
/// the DB round trip — only the two brief, synchronous check/insert sections
/// are serialized, and a sweep never captures the same room twice
/// concurrently, so no lost update is possible.
async fn capture_unread_counts(
    room: &Room,
    store: &Store,
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    last: &Mutex<HashMap<OwnedRoomId, UnreadCountsSnapshot>>,
    gone_upstream: &Mutex<HashSet<OwnedRoomId>>,
    held: &HeldRooms,
) -> Option<(u64, u64)> {
    let room_id = room.room_id();
    let cached = last
        .lock()
        .expect("unread-counts cache lock")
        .get(room_id)
        .copied();
    let gone = gone_upstream
        .lock()
        .expect("unread-counts gone-upstream lock")
        .contains(room_id);
    // Holdback, tombstone zeroing, and the gone-upstream pin live in
    // `unread_after`. A held increase returns here without a publish.
    let UnreadAfter::Ready { counts: snapshot } =
        unread_after(room, store, account_id, cached, gone, held).await
    else {
        return None;
    };
    if cached_unread_counts_match(cached, snapshot) {
        return None;
    }
    if let Err(err) = store
        .upsert_room_unread_counts(account_id, room_id.as_str(), snapshot.clamped())
        .await
    {
        tracing::warn!(%account_id, %room_id, error = %err, "failed to persist unread counts");
        return None;
    }
    last.lock()
        .expect("unread-counts cache lock")
        .insert(room_id.to_owned(), snapshot);
    let _ = live_tx.send(LiveFrame::UnreadCountsChanged(UnreadCountsFrame {
        account_id,
        room_id: room_id.as_str().to_owned(),
        notification_count: snapshot.notification,
        highlight_count: snapshot.highlight,
        unread_message_count: snapshot.messages,
    }));
    badge_counts_changed(cached, snapshot).then_some(snapshot.pair())
}

/// Whether a capture moved the badge counts push routing reads. A capture
/// that only moved the unread-message count is not a push observation: push
/// saw these badge counts already.
fn badge_counts_changed(
    cached: Option<UnreadCountsSnapshot>,
    snapshot: UnreadCountsSnapshot,
) -> bool {
    cached.map(UnreadCountsSnapshot::pair) != Some(snapshot.pair())
}

/// Cache, gone-upstream set, held rooms, and push ingress shared by the unread
/// sweeps.
struct UnreadPush {
    last: Arc<Mutex<HashMap<OwnedRoomId, UnreadCountsSnapshot>>>,
    gone: Arc<Mutex<HashSet<OwnedRoomId>>>,
    held: HeldRooms,
    push: crate::push::PushIngress,
}

/// Re-walk every currently-joined room and capture each one's unread counts,
/// with up to [`UNREAD_COUNTS_SWEEP_CONCURRENCY`] captures in flight at once
/// so an account with many rooms doesn't serialize one Postgres round trip
/// per room. Used both for the startup sweep and the periodic
/// [`UNREAD_COUNTS_RESWEEP`] backstop.
///
/// With `prune`, also drops stale state for rooms the account is no longer in,
/// both the in-memory dedup cache and the persisted `room_unread_counts` row
/// (PR review, issue #313) — without the latter, a left room's row would sit in
/// the table forever (invisible to `list_rooms`, which already filters left
/// rooms, but growing unbounded for a long-lived account that churns through
/// many rooms over time; previously only `ON DELETE CASCADE` on account
/// deletion cleaned these up). Only the periodic re-sweep passes `true`; see the
/// body for why the startup sweep must not prune.
async fn sweep_unread_counts(
    client: &Client,
    store: &Store,
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    unread: &UnreadPush,
    prune: bool,
) {
    use futures_util::stream::{self, StreamExt};

    let rooms = client.joined_rooms();
    // `client.joined_rooms()` is only authoritative once the SDK has loaded this
    // account's rooms. On the startup sweep it routinely is not — it can return a
    // handful of rooms, or none, while the room list is still hydrating — and
    // pruning against that list deletes rows for rooms the account is very much
    // still in. Observed on a 1755-room account: the startup sweep left five rows
    // standing and the following second re-inserted 758 of them.
    //
    // Pruning is housekeeping (ADR 0070: keep a left room's row from sitting in
    // the table forever — `list_rooms` already filters left rooms, so a stale row
    // is invisible, just unbounded), and it has no reason to run before the room
    // list is trustworthy. So the startup sweep never prunes; only the periodic
    // re-sweep does, five minutes in. The empty-list guard covers the same
    // failure at any later sweep: `delete_stale_room_unread_counts` documents an
    // empty `joined_room_ids` as deleting every row for the account, "correct
    // when the account currently has no joined rooms at all" — but nothing here
    // can tell that apart from a room list that has not loaded, and the two
    // outcomes are wildly asymmetric.
    if prune && !rooms.is_empty() {
        let joined: HashSet<OwnedRoomId> =
            rooms.iter().map(|room| room.room_id().to_owned()).collect();
        let removed: Vec<OwnedRoomId> = unread
            .last
            .lock()
            .expect("unread-counts cache lock")
            .keys()
            .filter(|room_id| !joined.contains(*room_id))
            .cloned()
            .collect();
        unread
            .last
            .lock()
            .expect("unread-counts cache lock")
            .retain(|room_id, _| joined.contains(room_id));
        for room_id in &removed {
            unread.push.room_dropped(account_id, room_id.as_str());
        }

        let joined_ids: Vec<String> = joined
            .iter()
            .map(|room_id| room_id.as_str().to_owned())
            .collect();
        if let Err(err) = store
            .delete_stale_room_unread_counts(account_id, &joined_ids)
            .await
        {
            tracing::warn!(%account_id, error = %err, "failed to prune stale unread-count rows");
        }
    }

    let push = unread.push.clone();
    let last = Arc::clone(&unread.last);
    let gone = Arc::clone(&unread.gone);
    stream::iter(rooms)
        .for_each_concurrent(UNREAD_COUNTS_SWEEP_CONCURRENCY, |room| {
            let push = push.clone();
            let last = Arc::clone(&last);
            let gone = Arc::clone(&gone);
            let held = &unread.held;
            async move {
                if let Some(pair) =
                    capture_unread_counts(&room, store, account_id, live_tx, &last, &gone, held)
                        .await
                {
                    push.observe(crate::push::count_observation(
                        account_id,
                        room.room_id().as_str(),
                        pair,
                    ));
                }
            }
        })
        .await;
}

/// Seed a fresh watcher's in-memory dedup cache from what's already
/// persisted (PR review, issue #313): without this, `last` starts empty on
/// every process restart/reconnect, so the very first startup sweep would
/// treat every joined room as "changed" and unconditionally re-upsert +
/// re-broadcast it, even when nothing actually changed since the last run.
/// A malformed persisted room id (should never happen — every row is
/// written by this same watcher) is logged and skipped rather than failing
/// the whole seed.
async fn seed_unread_counts_cache(
    store: &Store,
    account_id: Uuid,
) -> HashMap<OwnedRoomId, UnreadCountsSnapshot> {
    let rows = match store.room_unread_counts(account_id).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(
                %account_id, error = %err,
                "failed to read persisted unread counts; starting dedup cache empty"
            );
            return HashMap::new();
        }
    };
    let mut cache = HashMap::with_capacity(rows.len());
    for (room_id, counts) in rows {
        let Ok(parsed_room_id) = RoomId::parse(&room_id) else {
            tracing::warn!(%account_id, %room_id, "skipping malformed persisted room id");
            continue;
        };
        cache.insert(parsed_room_id, UnreadCountsSnapshot::from_persisted(counts));
    }
    cache
}

/// Read the set of rooms currently confirmed absent upstream (ADR 0090).
///
/// Called to seed the watcher and again at the top of every re-sweep, because
/// the table — not the in-memory set — is the source of truth. Suppression has to
/// be able to *stop*: a successful room-scoped send clears a room's row
/// (`SdkGateway::note_room_reachability`), and an accumulate-only set would keep
/// pinning that room's counts to zero for the rest of the process even though
/// the homeserver serves it again.
///
/// Returns `Err` rather than an empty set on a failed read, because "no room is
/// gone" and "we could not find out" are different answers and only one of them
/// is safe to act on. At the seed there is no prior state to lose, so the caller
/// starts empty; at a re-sweep the same value would drop every confirmed verdict
/// on one transient pool timeout, and the sweep immediately after would write
/// each purged room's stale non-zero SDK snapshot back and broadcast it — the
/// frozen badge this ADR exists to clear, restored for a full re-sweep window.
async fn read_gone_upstream_rooms(
    store: &Store,
    account_id: Uuid,
) -> Result<HashSet<OwnedRoomId>, axon_store::StoreError> {
    let rows = store.rooms_gone_upstream(account_id).await?;
    Ok(rows
        .iter()
        .filter_map(|room_id| match RoomId::parse(room_id) {
            Ok(parsed) => Some(parsed),
            Err(_) => {
                tracing::warn!(%account_id, %room_id, "skipping malformed persisted room id");
                None
            }
        })
        .collect())
}

/// Apply a re-sweep's re-read of the absent-upstream set, keeping the current
/// one if the read failed (ADR 0090).
///
/// Split out so the choice is testable without a store: it is a two-line
/// decision that was wrong once and is invisible in the loop it lives in. "No
/// room is gone" and "we could not find out" arrive here as different values and
/// must stay that way — replacing the set from an `Err` un-suppresses every
/// confirmed room, and the sweep that runs next writes each purged room's stale
/// non-zero snapshot back and broadcasts it.
fn apply_gone_upstream_refresh(
    gone_upstream: &Mutex<HashSet<OwnedRoomId>>,
    account_id: Uuid,
    refreshed: Result<HashSet<OwnedRoomId>, axon_store::StoreError>,
) {
    match refreshed {
        Ok(rooms) => {
            *gone_upstream
                .lock()
                .expect("unread-counts gone-upstream lock") = rooms;
        }
        Err(err) => {
            tracing::warn!(
                %account_id, error = %err,
                "failed to refresh rooms absent upstream; keeping the previous set"
            );
        }
    }
}

/// Verify rooms a failed room-scoped call flagged as suspect, and settle each
/// one (ADR 0090).
///
/// The flag itself proves nothing: the rejection Synapse returns for a purged
/// room (`404 M_UNKNOWN: Could not find event …`) names the *event*, and is
/// indistinguishable from "this particular event is unknown". So each suspect
/// room gets one bounded, room-scoped probe — the smallest state read there is,
/// `m.room.create` — and only a client rejection (`403`/`404`, see
/// [`probe_proves_room_absent`]) settles it as absent. A probe that succeeds
/// clears the suspicion; a homeserver failure or a transport error leaves the
/// row for the next pass, so an outage delays a verdict instead of fabricating
/// one.
///
/// At most [`UPSTREAM_PROBES_PER_SWEEP`] rooms per pass, and the remainder is
/// logged rather than silently dropped.
///
/// Checks `cancel` between probes. The loop is the one place in the unread
/// watcher that can hold the tick for minutes — `UPSTREAM_PROBES_PER_SWEEP`
/// sequential round trips, each up to [`UPSTREAM_PROBE_TIMEOUT`] — and its
/// caller's `select!` cannot observe cancellation until it returns, so without
/// this a shutdown would wait out the whole backlog. Abandoning mid-pass costs
/// nothing: every verdict is written durably as it is reached, and the rooms
/// left unprobed are still `suspect` for the next boot.
async fn reconcile_upstream_rooms(
    client: &Client,
    gate: &Arc<HomeserverGate>,
    store: &Store,
    account_id: Uuid,
    cancel: &CancellationToken,
) {
    use matrix_sdk::ruma::api::client::state::get_state_event_for_key;
    use matrix_sdk::ruma::events::StateEventType;

    let suspects = match store.suspect_upstream_rooms(account_id).await {
        Ok(suspects) => suspects,
        Err(err) => {
            tracing::warn!(%account_id, error = %err, "failed to read suspect rooms; skipping reconcile");
            return;
        }
    };
    if suspects.is_empty() {
        return;
    }
    if suspects.len() > UPSTREAM_PROBES_PER_SWEEP {
        tracing::debug!(
            %account_id,
            suspects = suspects.len(),
            probing = UPSTREAM_PROBES_PER_SWEEP,
            "deferring some suspect rooms to the next reconcile pass"
        );
    }

    for room_id in suspects.iter().take(UPSTREAM_PROBES_PER_SWEEP) {
        let Ok(parsed_room_id) = RoomId::parse(room_id) else {
            tracing::warn!(%account_id, %room_id, "skipping malformed persisted room id");
            continue;
        };
        let request = get_state_event_for_key::v3::Request::new(
            parsed_room_id.clone(),
            StateEventType::RoomCreate,
            String::new(),
        );
        // This pass runs on the unread watcher's resweep tick, so it waits for
        // the homeserver gate (ADR 0122) only briefly: a busy gate admits it in
        // turn, and a shut one leaves the remaining rooms suspect for the next
        // pass, as cancellation does.
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            permit = gate.acquire_briefly(UPSTREAM_PROBE_TIMEOUT, GATE_TURN_WAIT) => permit,
        };
        let Some(permit) = permit else {
            tracing::debug!(
                %account_id,
                "homeserver gate shut or cancelled; unprobed rooms stay suspect for the next pass"
            );
            return;
        };
        // Races cancellation rather than only checking between probes: an
        // in-flight probe can sit for `UPSTREAM_PROBE_TIMEOUT`, and shutdown
        // should not have to wait it out. `biased` so a token already cancelled
        // wins without starting another round trip. Cancelling drops the permit,
        // which frees its slot.
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::debug!(
                    %account_id,
                    "cancelled mid-reconcile; unprobed rooms stay suspect for the next pass"
                );
                return;
            }
            // One permit covers one attempt: with SDK retry on, a 5xx would be
            // re-sent until the timeout.
            outcome = tokio::time::timeout(
                UPSTREAM_PROBE_TIMEOUT,
                client.send(request).with_request_config(
                    RequestConfig::new()
                        .disable_retry()
                        .timeout(UPSTREAM_PROBE_TIMEOUT),
                ),
            ) => outcome,
        };
        permit.finish(outcome_of(&outcome));
        let (verdict, detail) = match outcome {
            Ok(result) => {
                let status = result
                    .as_ref()
                    .err()
                    .and_then(|err| err.as_client_api_error())
                    .map(|api_err| api_err.status_code.as_u16());
                let detail = match &result {
                    Ok(_) => "probe succeeded".to_owned(),
                    Err(err) => err.to_string(),
                };
                (probe_verdict(&result, status), detail)
            }
            Err(_elapsed) => {
                tracing::debug!(
                    %account_id, %room_id,
                    timeout_secs = UPSTREAM_PROBE_TIMEOUT.as_secs(),
                    "upstream room probe timed out; leaving the room suspect"
                );
                continue;
            }
        };

        if verdict == ProbeVerdict::Inconclusive {
            // The homeserver failed rather than answered. Leave the row — and
            // its `first_flagged_at` — exactly as it is, the same way the
            // timeout arm above does. Clearing here would erase a genuine
            // suspicion on a transient blip and take the room out of the probe
            // queue, since only `suspect` rows are re-probed.
            tracing::debug!(
                %account_id, %room_id, detail,
                "upstream room probe was inconclusive; leaving the room suspect"
            );
            continue;
        }

        if verdict == ProbeVerdict::Absent {
            let promoted = match store
                .mark_room_upstream_gone(account_id, room_id, &detail)
                .await
            {
                Ok(promoted) => promoted,
                Err(err) => {
                    tracing::warn!(%account_id, %room_id, error = %err, "failed to record a room as absent upstream");
                    continue;
                }
            };
            if !promoted {
                // A room-scoped call succeeded while this probe was in flight
                // and cleared the row. That is newer, stronger evidence than a
                // probe that has already returned, so the verdict is dropped
                // rather than written back over it.
                tracing::debug!(
                    %account_id, %room_id, detail,
                    "discarding an absent verdict: the room proved reachable while the probe ran"
                );
                continue;
            }
            // Nothing is inserted into the watcher's in-memory set here: the
            // caller re-reads it from the table right after this pass, so the
            // durable row stays the only place a verdict lives.
            //
            // `warn`: the room stays in the room list with its history, but it is
            // now inert — nothing sent to it will reach anyone.
            tracing::warn!(
                %account_id, %room_id, detail,
                "room is absent upstream; unread counts for it are pinned to zero"
            );
        } else {
            if let Err(err) = store
                .clear_room_upstream_reconcile(account_id, room_id)
                .await
            {
                tracing::warn!(%account_id, %room_id, error = %err, "failed to clear room reconcile state");
                continue;
            }
            tracing::debug!(%account_id, %room_id, detail, "suspect room answered upstream; suspicion cleared");
        }
    }
}

/// Keep `room_unread_counts` tracking matrix-sdk's client-side unread
/// notification/mention counts (issue #313, ADR 0070). These are derived from
/// synced read-receipt state and match the unread badge semantics Matrix
/// clients expose. This is what lets a freshly loaded/reloaded client show a
/// real unread count immediately, rather than only after observing a live
/// event this session.
///
/// The dedup cache (`last`) is seeded from what's already persisted (see
/// [`seed_unread_counts_cache`]) before anything else runs, so a
/// restart/reconnect's startup sweep only re-upserts and re-broadcasts rooms
/// whose counts actually changed since the last run — not unconditionally
/// every joined room.
///
/// Subscribes to `room_info_notable_update_receiver` *before* running the
/// startup sweep — matching the persist handlers' own "register before
/// starting sync" rule elsewhere in `run_account` — so a notable update that
/// lands mid-sweep is queued on the receiver rather than silently missed; the
/// dedup check in [`capture_unread_counts`] makes replaying it afterward a
/// harmless no-op if the sweep already observed the same value. After the
/// startup sweep, the watcher reacts to *every* `room_info_notable_update_receiver`
/// notification regardless of its `reasons` bitflag — there is no dedicated
/// "notification count changed" reason, so filtering on the existing flags
/// would be non-exhaustive — and dedups on the actual value diff. A `Lagged`
/// gap is not specially recovered: the watcher always re-derives the
/// *current* value rather than diffing the missed notification, so a dropped
/// update for a room self-heals the next time anything about that room
/// changes, backstopped by a periodic full re-sweep. Runs until `cancel`
/// fires or the update stream closes.
pub(crate) async fn watch_unread_counts(
    client: Client,
    gate: Arc<HomeserverGate>,
    store: Store,
    account_id: Uuid,
    live_tx: broadcast::Sender<LiveFrame>,
    cancel: CancellationToken,
    push: crate::push::PushIngress,
) {
    let unread = UnreadPush {
        last: Arc::new(Mutex::new(
            seed_unread_counts_cache(&store, account_id).await,
        )),
        gone: Arc::new(Mutex::new(
            read_gone_upstream_rooms(&store, account_id)
                .await
                .unwrap_or_else(|err| {
                    tracing::warn!(
                        %account_id, error = %err,
                        "failed to read rooms absent upstream; starting that set empty"
                    );
                    HashSet::new()
                }),
        )),
        held: HeldRooms::default(),
        push,
    };
    // Beside the watcher rather than in its loop: a page can take a minute. The
    // worker is told to stop and waited for, never dropped, because it may be
    // writing a page to the SDK's event cache.
    let worker_cancel = cancel.child_token();
    let holds = crate::receipt_settle::ReceiptHolds {
        store: &store,
        account_id,
    };
    tokio::join!(
        async {
            watch_unread_updates(
                &client, &gate, &store, account_id, &live_tx, &cancel, &unread,
            )
            .await;
            worker_cancel.cancel();
        },
        crate::receipt_settle::run(
            &client,
            &gate,
            account_id,
            &unread.held,
            &holds,
            &worker_cancel,
        ),
    );
}

/// The body of [`watch_unread_counts`], once its caches are seeded.
async fn watch_unread_updates(
    client: &Client,
    gate: &Arc<HomeserverGate>,
    store: &Store,
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    cancel: &CancellationToken,
    unread: &UnreadPush,
) {
    let mut updates = client.room_info_notable_update_receiver();
    sweep_unread_counts(client, store, account_id, live_tx, unread, false).await;

    // The first tick of `interval` fires immediately; defer it by one period
    // so the resweep timer doesn't immediately re-run what the startup sweep
    // above just did.
    let mut resweep = tokio::time::interval_at(
        tokio::time::Instant::now() + UNREAD_COUNTS_RESWEEP,
        UNREAD_COUNTS_RESWEEP,
    );
    resweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = resweep.tick() => {
                // Probe first, then re-read the verdicts, then sweep: a room
                // confirmed gone in this pass is zeroed by the sweep that
                // follows rather than waiting five more minutes, and a room
                // whose row was cleared since the last pass stops being
                // suppressed in the same window.
                reconcile_upstream_rooms(client, gate, store, account_id, cancel).await;
                // `reconcile_upstream_rooms` returns on cancellation rather than
                // finishing its backlog, so re-check before starting the two
                // steps that follow: a store read plus a full sweep of up to
                // `UNREAD_COUNTS_SWEEP_CONCURRENCY` concurrent writes. Without
                // this, a shutdown signalled mid-probe still waits both of them
                // out before the outer `select!` gets to look at the token
                // again, which is the delay probing races to avoid.
                if cancel.is_cancelled() {
                    return;
                }
                // Only on a successful read; a failed one keeps the previous
                // set. See `apply_gone_upstream_refresh`.
                apply_gone_upstream_refresh(
                    &unread.gone,
                    account_id,
                    read_gone_upstream_rooms(store, account_id).await,
                );
                sweep_unread_counts(client, store, account_id, live_tx, unread, true).await;
            }
            update = updates.recv() => match update {
                Ok(update) => {
                    if let Some(room) = client.get_room(&update.room_id) {
                        if let Some(pair) = capture_unread_counts(
                            &room, store, account_id, live_tx, &unread.last, &unread.gone, &unread.held,
                        )
                        .await
                        {
                            unread.push.observe(crate::push::count_observation(
                                account_id,
                                room.room_id().as_str(),
                                pair,
                            ));
                        }
                    }
                }
                // We always re-derive the current value rather than diff the missed
                // notification, so a lagged gap is self-healing — see the doc comment
                // above — and needs no special recovery beyond the periodic re-sweep.
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// Keep `room_invites` tracking matrix-sdk's invited rooms (issue #279, ADR
/// 0091). Invited rooms never land in `events`, so this watcher is the only
/// write path that makes them listable. Dedup cache is seeded from what's
/// already persisted so a restart does not re-broadcast every standing invite.
///
/// Subscribe before the startup sweep so a notable update mid-sweep is
/// queued rather than missed. React to every notable update (no dedicated
/// invite reason bit) and dedup on the display snapshot. A `Lagged` gap is
/// self-healing via the next update or the periodic re-sweep.
///
/// It never joins a room. When the user accepts a DM invite, in any client, it
/// makes the room a verification candidate (ADR 0040, [`settle_invite`]).
#[allow(clippy::too_many_arguments)]
async fn watch_invites(
    client: Client,
    store: Store,
    manager: ClientManager,
    account_id: Uuid,
    account_user_id: String,
    live_tx: broadcast::Sender<LiveFrame>,
    verification_rooms: VerificationRooms,
    cancel: CancellationToken,
) {
    let last: Mutex<InvitesCache> = Mutex::new(seed_invites_cache(&store, account_id).await);

    let mut updates = client.room_info_notable_update_receiver();
    sweep_invites(
        &client,
        &store,
        &manager,
        account_id,
        &account_user_id,
        &live_tx,
        &last,
        &verification_rooms,
    )
    .await;

    let mut resweep = tokio::time::interval_at(
        tokio::time::Instant::now() + INVITES_RESWEEP,
        INVITES_RESWEEP,
    );
    resweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = resweep.tick() => {
                sweep_invites(
                    &client,
                    &store,
                    &manager,
                    account_id,
                    &account_user_id,
                    &live_tx,
                    &last,
                    &verification_rooms,
                )
                .await;
            }
            update = updates.recv() => match update {
                Ok(update) => {
                    if let Some(room) = client.get_room(&update.room_id) {
                        capture_invite(
                            &room,
                            &store,
                            &manager,
                            account_id,
                            &account_user_id,
                            &live_tx,
                            &last,
                            &verification_rooms,
                        )
                        .await;
                    }
                    // `get_room` returning None is not "invite withdrawn" —
                    // the room list may not have hydrated this id yet (ADR 0091).
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// The watcher's view of `room_invites`: what it has already persisted and
/// announced, so a repeat of the same snapshot is neither re-written nor
/// re-broadcast.
///
/// `seeded` records whether `rows` is known to mirror the table. Until it
/// does, a cache miss means "we don't know", not "there is no row" — reading
/// it as absence is what would let a failed seed disable pruning and let a
/// row deleted out of band stay invisible (ADR 0091).
#[derive(Default)]
struct InvitesCache {
    seeded: bool,
    rows: HashMap<OwnedRoomId, RoomInviteSnapshot>,
}

async fn seed_invites_cache(store: &Store, account_id: Uuid) -> InvitesCache {
    match store.room_invite_snapshots(account_id).await {
        Ok(rows) => InvitesCache {
            seeded: true,
            rows: parse_invite_rows(account_id, rows),
        },
        Err(err) => {
            tracing::warn!(
                %account_id, error = %err,
                "failed to read persisted invites; dedup cache starts unseeded \
                 and the first sweep re-reads it"
            );
            InvitesCache::default()
        }
    }
}

fn parse_invite_rows(
    account_id: Uuid,
    rows: Vec<(String, RoomInviteSnapshot)>,
) -> HashMap<OwnedRoomId, RoomInviteSnapshot> {
    let mut cache = HashMap::with_capacity(rows.len());
    for (room_id, snapshot) in rows {
        let Ok(parsed) = RoomId::parse(&room_id) else {
            tracing::warn!(%account_id, %room_id, "skipping malformed persisted invite room id");
            continue;
        };
        cache.insert(parsed, snapshot);
    }
    cache
}

/// Drop a cached invite whose room is no longer `Invited`. Used when a
/// notable update or sweep sees `get_room` return a room whose
/// `state() != Invited`. `get_room` returning `None` is **not** treated
/// as withdrawn here (ADR 0091: that is a hydration miss, not absence).
///
/// Returns whether this dropped a DM invite. A deleted row the cache did not
/// hold (it was unseeded) counts as one, since nothing says it was not.
async fn drop_invite_if_known(
    store: &Store,
    account_id: Uuid,
    room_id: &RoomId,
    live_tx: &broadcast::Sender<LiveFrame>,
    last: &Mutex<InvitesCache>,
) -> bool {
    {
        // Only a cache known to mirror the table can rule the delete out.
        // While unseeded, fall through and let the store answer.
        let cache = last.lock().expect("invites cache lock");
        if cache.seeded && !cache.rows.contains_key(room_id) {
            return false;
        }
    }
    match store.delete_room_invite(account_id, room_id.as_str()).await {
        Ok(deleted) => {
            let cached = last
                .lock()
                .expect("invites cache lock")
                .rows
                .remove(room_id);
            if deleted {
                tracing::info!(%account_id, %room_id, "dropped pending invite");
                let _ = live_tx.send(LiveFrame::InviteRemoved(InviteRemovedFrame {
                    account_id,
                    room_id: room_id.as_str().to_owned(),
                }));
            }
            cached.map_or(deleted, |invite| invite.is_direct)
        }
        Err(err) => {
            tracing::warn!(%account_id, %room_id, error = %err, "failed to delete pending invite");
            false
        }
    }
}

/// Drop the pending invite of a `room` that is no longer `Invited`, and if it
/// was a DM the user joined, hold the room subscribed for a while (ADR 0040).
///
/// To verify a user they have no DM with, a client creates one, invites them and
/// sends the `m.key.verification.request` into it. That event is not readable
/// before the join, and after it a room outside the sliding-sync window gets no
/// timeline events. The `room_invites` row is what tells an accepted invite from
/// any other joined room, and it survives a restart.
async fn settle_invite(
    room: &Room,
    store: &Store,
    account_id: Uuid,
    live_tx: &broadcast::Sender<LiveFrame>,
    last: &Mutex<InvitesCache>,
    verification_rooms: &VerificationRooms,
) {
    let room_id = room.room_id();
    let was_direct = drop_invite_if_known(store, account_id, room_id, live_tx, last).await;
    if was_direct && room.state() == RoomState::Joined {
        tracing::info!(
            %account_id,
            %room_id,
            "DM invite accepted; subscribing to the room in case it carries a verification request"
        );
        verification_rooms.add_candidate(account_id, room_id.to_owned());
    }
}

#[allow(clippy::too_many_arguments)]
async fn capture_invite(
    room: &Room,
    store: &Store,
    manager: &ClientManager,
    account_id: Uuid,
    account_user_id: &str,
    live_tx: &broadcast::Sender<LiveFrame>,
    last: &Mutex<InvitesCache>,
    verification_rooms: &VerificationRooms,
) {
    let room_id = room.room_id().to_owned();
    if room.state() != RoomState::Invited {
        settle_invite(room, store, account_id, live_tx, last, verification_rooms).await;
        return;
    }

    // The homeserver has told us it does not know this room (ADR 0094). The
    // SDK offers no way to evict a room from its in-memory list, so it will
    // keep reporting `Invited` until the process restarts — re-persisting the
    // row every sweep and undoing the reject the user just performed. This is
    // the one case where absence of the room upstream is *positive* evidence,
    // established per-room by a `404`, so ADR 0091's guardrail is satisfied.
    if manager.is_room_dead(account_id, &room_id) {
        drop_invite_if_known(store, account_id, &room_id, live_tx, last).await;
        return;
    }

    let details = match room.invite_details().await {
        Ok(details) => details,
        Err(err) => {
            tracing::warn!(
                %account_id,
                %room_id,
                error = %err,
                "failed to read invite details; leaving persisted row untouched"
            );
            return;
        }
    };

    let is_direct = match room.is_direct().await {
        Ok(is_direct) => is_direct,
        Err(err) => {
            tracing::warn!(
                %account_id,
                %room_id,
                error = %err,
                "failed to read whether the invite is a DM; leaving persisted row untouched"
            );
            return;
        }
    };

    let snapshot = RoomInviteSnapshot {
        name: room.name(),
        avatar_url: room.avatar_url().map(|url| url.to_string()),
        topic: room.topic(),
        canonical_alias: room.canonical_alias().map(|alias| alias.to_string()),
        room_type: room.room_type().map(|room_type| room_type.to_string()),
        inviter_user_id: details.inviter_id.as_str().to_owned(),
        inviter_display_name: details
            .inviter
            .as_ref()
            .and_then(|member| member.display_name().map(str::to_owned)),
        is_direct,
        encrypted: room.encryption_state().is_encrypted(),
    };

    {
        // An unseeded cache cannot prove the row is still there, so re-upsert
        // rather than trust a match. Skipping the write when the row has in
        // fact been deleted is what would strand a still-pending invite.
        let cache = last.lock().expect("invites cache lock");
        if cache.seeded && cache.rows.get(&room_id) == Some(&snapshot) {
            return;
        }
    }

    let invited_at = match store
        .upsert_room_invite(account_id, room_id.as_str(), &snapshot)
        .await
    {
        Ok(invited_at) => invited_at,
        Err(err) => {
            tracing::warn!(%account_id, %room_id, error = %err, "failed to persist pending invite");
            return;
        }
    };

    last.lock()
        .expect("invites cache lock")
        .rows
        .insert(room_id.clone(), snapshot.clone());

    tracing::info!(
        %account_id,
        %room_id,
        inviter_user_id = %snapshot.inviter_user_id,
        "persisted pending invite"
    );
    let _ = live_tx.send(LiveFrame::InviteAdded(InviteAddedFrame {
        account_id,
        account_user_id: account_user_id.to_owned(),
        room_id: room_id.as_str().to_owned(),
        name: snapshot.name,
        avatar_url: snapshot.avatar_url,
        topic: snapshot.topic,
        canonical_alias: snapshot.canonical_alias,
        room_type: snapshot.room_type,
        inviter_user_id: snapshot.inviter_user_id,
        inviter_display_name: snapshot.inviter_display_name,
        is_direct: snapshot.is_direct,
        encrypted: snapshot.encrypted,
        invited_at,
    }));
}

/// Re-walk currently-invited rooms and capture each snapshot, and drop rows
/// for rooms we can *positively* see are no longer invited (ADR 0091):
/// `get_room` returned and `state() != Invited`.
///
/// Absence from `invited_rooms()` is deliberately not a prune signal.
/// `invited_rooms()` is `rooms_filtered(INVITED)` over the SDK's in-memory
/// room store — the same partial knowledge that makes `get_room` return
/// `None` for a still-pending invite. A non-empty list is no proof the list
/// is *complete*, so pruning against it can delete valid invites whenever
/// the SDK has hydrated some but not all of them; the row is only re-created
/// later with a fresh `invited_at`, re-sorting the user's inbox. Every delete
/// here needs per-room evidence instead.
#[allow(clippy::too_many_arguments)]
async fn sweep_invites(
    client: &Client,
    store: &Store,
    manager: &ClientManager,
    account_id: Uuid,
    account_user_id: &str,
    live_tx: &broadcast::Sender<LiveFrame>,
    last: &Mutex<InvitesCache>,
    verification_rooms: &VerificationRooms,
) {
    use futures_util::stream::{self, StreamExt};

    // Reconcile the dedup cache against what is actually persisted, before
    // anything reads it. This is the watcher's recovery path for both a
    // failed seed and rows deleted out of band — `POST .../leave` writes
    // `room_invites` directly, and a stale cache entry would otherwise
    // suppress the re-persist for the life of the process.
    match store.room_invite_snapshots(account_id).await {
        Ok(rows) => {
            let mut cache = last.lock().expect("invites cache lock");
            cache.rows = parse_invite_rows(account_id, rows);
            cache.seeded = true;
        }
        Err(err) => {
            tracing::warn!(
                %account_id, error = %err,
                "failed to re-read persisted invites; sweeping against a stale cache"
            );
        }
    }

    // Positive-absence: any persisted room the SDK now reports as joined or
    // left is no longer an invite. Safe on the startup sweep too — `get_room`
    // returning a non-invited room is not a hydration miss.
    let known_ids: Vec<OwnedRoomId> = last
        .lock()
        .expect("invites cache lock")
        .rows
        .keys()
        .cloned()
        .collect();
    for room_id in known_ids {
        match client.get_room(&room_id) {
            Some(room) if room.state() != RoomState::Invited => {
                settle_invite(&room, store, account_id, live_tx, last, verification_rooms).await;
            }
            Some(_) | None => {}
        }
    }

    // Rooms the homeserver denied knowing (ADR 0094). A failed *accept* learns
    // this without going anywhere near `room_invites`, so the drop has to
    // happen here rather than in the join route — which is also what emits the
    // `invite.removed` frame for it.
    for room_id in manager.dead_rooms_for(account_id) {
        drop_invite_if_known(store, account_id, &room_id, live_tx, last).await;
    }

    stream::iter(client.invited_rooms())
        .for_each_concurrent(INVITES_SWEEP_CONCURRENCY, |room| async move {
            capture_invite(
                &room,
                store,
                manager,
                account_id,
                account_user_id,
                live_tx,
                last,
                verification_rooms,
            )
            .await;
        })
        .await;
}

/// [`watch_invites`] against a real SDK client and a stub homeserver: only the
/// user answers an invite, and accepting a DM makes it a verification candidate
/// (#1384, ADR 0040).
#[cfg(test)]
mod invite_watcher_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axon_core::LiveFrame;
    use axon_store::{Account, Store};
    use axum::{extract::Request, Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::config::SyncSettings;
    use matrix_sdk::ruma::OwnedRoomId;
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{Client, RoomState, SessionMeta, SessionTokens};
    use serde_json::{json, Value};
    use tokio::sync::broadcast;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::watch_invites;
    use crate::manager::ClientManager;
    use crate::verification::VerificationRooms;
    use axon_core::SyncConfig;

    /// What the stub homeserver serves next and has received.
    #[derive(Default)]
    struct Homeserver {
        rooms: Mutex<Value>,
        requests: Mutex<Vec<String>>,
    }

    struct Fixture {
        homeserver: Arc<Homeserver>,
        client: Client,
        store: Store,
        account: Account,
        room_id: OwnedRoomId,
        live_tx: broadcast::Sender<LiveFrame>,
        candidates: VerificationRooms,
        data_dir: tempfile::TempDir,
    }

    struct Watcher {
        frames: broadcast::Receiver<LiveFrame>,
        cancel: CancellationToken,
        handle: JoinHandle<()>,
    }

    impl Watcher {
        async fn next_frame(&mut self) -> LiveFrame {
            tokio::time::timeout(Duration::from_secs(10), self.frames.recv())
                .await
                .expect("the watcher announces the change")
                .unwrap()
        }

        /// The watcher finishes the update it is on before it stops.
        async fn stop(self) {
            self.cancel.cancel();
            self.handle.await.unwrap();
        }
    }

    impl Fixture {
        async fn new() -> Self {
            let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
                .await
                .unwrap();
            let user_id = format!("@invited-{}:localhost", Uuid::new_v4());

            let homeserver = Arc::new(Homeserver::default());
            let app = Router::new().fallback({
                let homeserver = homeserver.clone();
                move |request: Request| async move {
                    let path = request.uri().path().to_owned();
                    let body = if path.ends_with("/sync") {
                        // The SDK skips a response whose token it has seen.
                        json!({
                            "next_batch": Uuid::new_v4().to_string(),
                            "rooms": homeserver.rooms.lock().unwrap().take(),
                        })
                    } else {
                        json!({})
                    };
                    homeserver.requests.lock().unwrap().push(path);
                    Json(body)
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let account = store.upsert_account(&user_id, &url).await.unwrap();
            let client = Client::builder()
                .homeserver_url(url)
                .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
                .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
                .build()
                .await
                .unwrap();
            client
                .matrix_auth()
                .restore_session(
                    MatrixSession {
                        meta: SessionMeta {
                            user_id: user_id.parse().unwrap(),
                            device_id: "INVITETEST".into(),
                        },
                        tokens: SessionTokens {
                            access_token: "fixture-token".to_owned(),
                            refresh_token: None,
                        },
                    },
                    RoomLoadSettings::default(),
                )
                .await
                .unwrap();
            Self {
                homeserver,
                client,
                store,
                account,
                room_id: "!invite:localhost".try_into().unwrap(),
                live_tx: broadcast::channel(16).0,
                candidates: VerificationRooms::new(),
                data_dir: tempfile::tempdir().unwrap(),
            }
        }

        fn watch(&self) -> Watcher {
            let cancel = CancellationToken::new();
            let config = SyncConfig {
                data_dir: self.data_dir.path().to_owned(),
                store_key: Some("test-key".to_owned()),
                ..SyncConfig::default()
            };
            Watcher {
                frames: self.live_tx.subscribe(),
                handle: tokio::spawn(watch_invites(
                    self.client.clone(),
                    self.store.clone(),
                    ClientManager::new(self.store.clone(), config),
                    self.account.account_id,
                    self.account.user_id.clone(),
                    self.live_tx.clone(),
                    self.candidates.clone(),
                    cancel.clone(),
                )),
                cancel,
            }
        }

        /// Sync a response in which our membership of the room is `membership`.
        async fn sync_membership(&self, membership: &str, is_direct: bool) {
            let member = json!({
                "type": "m.room.member",
                "state_key": self.account.user_id,
                "sender": if membership == "invite" {
                    "@peer:localhost"
                } else {
                    self.account.user_id.as_str()
                },
                "event_id": format!("${membership}"),
                "origin_server_ts": 1,
                "content": { "membership": membership, "is_direct": is_direct },
            });
            let (section, room) = match membership {
                "invite" => ("invite", json!({ "invite_state": { "events": [member] } })),
                _ => (
                    membership,
                    json!({ "timeline": { "events": [member] }, "state": { "events": [] } }),
                ),
            };
            *self.homeserver.rooms.lock().unwrap() =
                json!({ section: { self.room_id.as_str(): room } });
            self.client
                .sync_once(SyncSettings::new().timeout(Duration::ZERO))
                .await
                .unwrap();
        }

        fn state(&self) -> RoomState {
            self.client.get_room(&self.room_id).unwrap().state()
        }

        fn candidates(&self) -> Vec<OwnedRoomId> {
            self.candidates.live_candidates(self.account.account_id)
        }

        async fn is_listed(&self) -> bool {
            let invites = self
                .store
                .room_invite_snapshots(self.account.account_id)
                .await
                .unwrap();
            invites.iter().any(|(id, _)| id == self.room_id.as_str())
        }

        async fn finish(self) {
            let requests = self.homeserver.requests.lock().unwrap().clone();
            assert!(
                !requests.iter().any(|path| path.contains("/join")),
                "axon joined a room on its own: {requests:?}"
            );
            self.store
                .delete_account_row(self.account.account_id)
                .await
                .unwrap();
        }
    }

    /// Answer an invite in some other client, and check whether that makes its
    /// room a candidate.
    async fn check_answer(is_direct: bool, answer: &str, is_candidate: bool) {
        let fixture = Fixture::new().await;
        let mut watcher = fixture.watch();

        fixture.sync_membership("invite", is_direct).await;
        assert!(matches!(
            watcher.next_frame().await,
            LiveFrame::InviteAdded(frame) if frame.is_direct == is_direct
        ));
        assert!(fixture.is_listed().await);
        assert_eq!(fixture.state(), RoomState::Invited);
        assert!(
            fixture.candidates().is_empty(),
            "a pending invite is not a candidate"
        );

        fixture.sync_membership(answer, is_direct).await;
        assert!(matches!(
            watcher.next_frame().await,
            LiveFrame::InviteRemoved(_)
        ));
        watcher.stop().await;
        assert!(!fixture.is_listed().await);
        let expected: &[OwnedRoomId] = if is_candidate {
            std::slice::from_ref(&fixture.room_id)
        } else {
            &[]
        };
        assert_eq!(fixture.candidates(), expected);
        fixture.finish().await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_accepted_dm_invite_becomes_a_verification_candidate() {
        check_answer(true, "join", true).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_accepted_room_invite_is_no_candidate() {
        check_answer(false, "join", false).await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_declined_dm_invite_is_no_candidate() {
        check_answer(true, "leave", false).await;
    }

    /// The user can accept in another client while Axon is down. The stored
    /// invite is then what tells the room from any other joined one.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_dm_invite_accepted_between_runs_becomes_a_candidate() {
        let fixture = Fixture::new().await;
        let mut watcher = fixture.watch();
        fixture.sync_membership("invite", true).await;
        watcher.next_frame().await;
        watcher.stop().await;

        fixture.sync_membership("join", true).await;
        assert!(fixture.candidates().is_empty());

        let mut watcher = fixture.watch();
        assert!(matches!(
            watcher.next_frame().await,
            LiveFrame::InviteRemoved(_)
        ));
        watcher.stop().await;
        assert_eq!(fixture.candidates(), std::slice::from_ref(&fixture.room_id));
        fixture.finish().await;
    }
}

#[cfg(test)]
mod offline_flap_tests {
    use super::*;

    #[test]
    fn a_run_that_stayed_up_resets_the_backoff() {
        let next = BACKOFF_START * 8;
        let short = BACKOFF_MAX - Duration::from_millis(1);
        assert_eq!(backoff_after(short, next), next);
        assert_eq!(backoff_after(BACKOFF_MAX, next), BACKOFF_START);
    }

    #[test]
    fn a_loop_reaches_the_limit_and_separate_outages_do_not() {
        let start = tokio::time::Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);

        let mut flaps = OfflineFlaps::default();
        let looping: Vec<bool> = (0..5).map(|n| flaps.looping(at(n * 100))).collect();
        assert_eq!(looping, [false, false, false, false, true]);

        // One blip every three seconds, for five minutes.
        let mut flaps = OfflineFlaps::default();
        assert!((0..100).all(|n| !flaps.looping(at(n * 3_000))));
        assert!(
            flaps.0.len() < OFFLINE_FLAP_LIMIT,
            "old entries are dropped"
        );
    }
}

#[cfg(test)]
mod unread_counts_tests {
    use super::{
        badge_counts_changed, cached_unread_counts_match, hold_unread_increase, saturating_i64,
        unread_counts_fell, unread_counts_increased, unread_messages_increased, HeldFall,
        UnreadAfter, UnreadCountsSnapshot,
    };
    use axon_store::RoomUnreadCounts;

    fn counts(notification: u64, highlight: u64, messages: u64) -> UnreadCountsSnapshot {
        UnreadCountsSnapshot::new(notification, highlight, messages)
    }

    #[test]
    fn unread_snapshot_keeps_all_three_counts_together() {
        assert_eq!(
            counts(14, 2, 20),
            UnreadCountsSnapshot {
                notification: 14,
                highlight: 2,
                messages: 20,
            }
        );
    }

    #[test]
    fn unread_snapshot_pair_is_the_badge_counts_push_reads() {
        assert_eq!(counts(3, 1, 9).pair(), (3, 1));
    }

    #[test]
    fn unread_snapshot_clamps_the_persisted_values() {
        assert_eq!(
            counts(u64::MAX, 7, u64::MAX).clamped(),
            RoomUnreadCounts {
                notification_count: i64::MAX,
                highlight_count: 7,
                unread_message_count: i64::MAX,
            }
        );
        assert_eq!(saturating_i64(8), 8);
    }

    #[test]
    fn unread_snapshot_round_trips_a_persisted_row() {
        let snapshot = counts(4, 1, 12);
        assert_eq!(
            UnreadCountsSnapshot::from_persisted(snapshot.clamped()),
            snapshot
        );
        // Never written by the watcher, but a negative count must not wrap.
        assert_eq!(
            UnreadCountsSnapshot::from_persisted(RoomUnreadCounts {
                notification_count: -1,
                highlight_count: 0,
                unread_message_count: -5,
            }),
            counts(0, 0, 0)
        );
    }

    #[test]
    fn cached_unread_counts_match_only_when_every_count_matches() {
        let cached = Some(counts(3, 1, 5));

        assert!(cached_unread_counts_match(cached, counts(3, 1, 5)));
        assert!(!cached_unread_counts_match(cached, counts(4, 1, 5)));
        assert!(!cached_unread_counts_match(cached, counts(3, 2, 5)));
        // A muted room: only the message count moves, and that alone must
        // reach the store and the live frame.
        assert!(!cached_unread_counts_match(cached, counts(3, 1, 6)));
        assert!(!cached_unread_counts_match(None, counts(0, 0, 0)));
    }

    #[test]
    fn unread_counts_increased_when_either_badge_count_rises() {
        let cached = Some(counts(3, 1, 5));

        assert!(unread_counts_increased(cached, counts(4, 1, 5)));
        assert!(unread_counts_increased(cached, counts(3, 2, 5)));
        assert!(!unread_counts_increased(cached, counts(3, 1, 5)));
        // The message count has its own hold; it is not a badge increase.
        assert!(!unread_counts_increased(cached, counts(3, 1, 9)));
    }

    #[test]
    fn unread_counts_fell_when_any_count_does() {
        let cached = counts(3, 1, 5);

        assert!(unread_counts_fell(cached, counts(2, 1, 5)));
        assert!(unread_counts_fell(cached, counts(3, 0, 9)));
        assert!(unread_counts_fell(cached, counts(4, 1, 4)));
        assert!(!unread_counts_fell(cached, counts(3, 1, 5)));
        assert!(!unread_counts_fell(cached, counts(4, 1, 6)));
    }

    fn held_fall(before: Option<HeldFall>, oldest: &str, sdk: UnreadCountsSnapshot) -> HeldFall {
        HeldFall::next(before, Some(oldest.to_owned()), counts(3, 0, 5), sdk, true)
    }

    #[test]
    fn a_held_fall_follows_what_is_new() {
        let fall = held_fall(None, "$a", counts(1, 0, 1));
        assert_eq!(fall.counts(counts(1, 0, 1)), counts(3, 0, 5));

        // The same hold goes on: it is not measured from the last capture, so a
        // capture whose counts were not stored loses nothing.
        let fall = held_fall(Some(fall), "$a", counts(2, 1, 3));
        assert_eq!(fall.counts(counts(2, 1, 3)), counts(4, 1, 7));
        // A message in it was deleted.
        assert_eq!(fall.counts(counts(2, 1, 2)), counts(4, 1, 6));
    }

    /// Loading older events raises matrix-sdk's counts too, but those were in
    /// the kept counts already.
    #[test]
    fn a_held_fall_does_not_count_events_that_were_loaded() {
        let fall = held_fall(None, "$b", counts(1, 0, 1));
        let fall = held_fall(Some(fall), "$a", counts(2, 0, 4));
        assert_eq!(fall.counts(counts(2, 0, 4)), counts(3, 0, 5));
        assert_eq!(fall.counts(counts(3, 0, 5)), counts(4, 0, 6));

        // Nor can it tell when it does not know the oldest event.
        let unknown =
            |before, sdk| HeldFall::next(before, None, counts(3, 0, 5), sdk, true).counts(sdk);
        let before = HeldFall::next(None, None, counts(3, 0, 5), counts(1, 0, 1), true);
        assert_eq!(unknown(Some(before), counts(1, 0, 4)), counts(3, 0, 5));
    }

    /// The first counts were taken just before older events were unloaded, so
    /// they cover more than the later ones.
    #[test]
    fn a_held_fall_does_not_follow_counts_that_left_out_events() {
        let next = |before, sdk| {
            HeldFall::next(before, Some("$a".to_owned()), counts(9, 2, 15), sdk, false)
        };
        let fall = next(None, counts(8, 0, 14));
        // The mention is new, whatever the other counts left out.
        let fall = next(Some(fall), counts(1, 1, 2));
        assert_eq!(fall.counts(counts(1, 1, 2)), counts(9, 3, 15));

        let fall = next(Some(fall), counts(2, 1, 3));
        assert_eq!(fall.counts(counts(2, 1, 3)), counts(10, 3, 16));
    }

    /// One count is above the stored one while another is below it.
    #[test]
    fn a_held_fall_keeps_a_higher_count_only_if_the_receipts_are_settled() {
        let next = |settled| HeldFall::next(None, None, counts(3, 0, 5), counts(1, 1, 1), settled);

        assert_eq!(next(true).counts(counts(1, 1, 1)), counts(3, 1, 5));
        assert_eq!(next(false).counts(counts(1, 1, 1)), counts(3, 0, 5));
    }

    #[test]
    fn unread_messages_increased_only_when_the_message_count_rises() {
        let cached = Some(counts(3, 1, 5));

        assert!(unread_messages_increased(cached, counts(3, 1, 6)));
        assert!(!unread_messages_increased(cached, counts(9, 9, 5)));
        assert!(!unread_messages_increased(cached, counts(0, 0, 0)));
        // The restart case, as for the badge counts below.
        assert!(unread_messages_increased(None, counts(0, 0, 32)));
        assert!(!unread_messages_increased(None, counts(0, 0, 0)));
    }

    #[test]
    fn unread_counts_decrease_is_not_an_increase() {
        // The phantom guard must still let a room self-correct downwards while
        // matrix-sdk holds an unmatched receipt, so a count that only falls is
        // never treated as an increase — including all the way to zero.
        let cached = Some(counts(32, 4, 40));

        assert!(!unread_counts_increased(cached, counts(0, 0, 0)));
        assert!(!unread_counts_increased(cached, counts(5, 4, 40)));
        assert!(!unread_messages_increased(cached, counts(5, 4, 6)));
        // A mixed move still counts as an increase: the risen count is the one
        // that would surface a phantom badge.
        assert!(unread_counts_increased(cached, counts(5, 9, 40)));
    }

    #[test]
    fn unread_counts_treat_a_missing_cache_entry_as_zero() {
        // The restart case: the persisted row is gone (or was never written),
        // so the first nonzero value the SDK reports must read as an increase —
        // otherwise a fallback-anchor count of 32 in a silent room would be
        // written as if it were the room's true state.
        assert!(unread_counts_increased(None, counts(32, 0, 0)));
        assert!(!unread_counts_increased(None, counts(0, 0, 0)));
    }

    #[test]
    fn a_message_only_change_is_not_a_push_observation() {
        let cached = Some(counts(3, 1, 5));

        assert!(!badge_counts_changed(cached, counts(3, 1, 6)));
        assert!(badge_counts_changed(cached, counts(2, 1, 6)));
        assert!(badge_counts_changed(cached, counts(3, 0, 5)));
        // The first capture of a room is one, as it was before the message
        // count existed.
        assert!(badge_counts_changed(None, counts(0, 0, 0)));
    }

    #[test]
    fn a_held_message_rise_keeps_the_cached_message_count() {
        let cached = Some(counts(0, 0, 2));

        assert_eq!(
            hold_unread_increase(cached, counts(0, 0, 5)),
            UnreadAfter::Ready {
                counts: counts(0, 0, 2)
            }
        );
        // Nothing cached reads as zero, so the first capture of a muted room
        // under unmatched receipts writes no message count yet.
        assert_eq!(
            hold_unread_increase(None, counts(0, 0, 5)),
            UnreadAfter::Ready {
                counts: counts(0, 0, 0)
            }
        );
    }

    #[test]
    fn a_held_message_rise_lets_a_badge_fall_land() {
        assert_eq!(
            hold_unread_increase(Some(counts(4, 1, 6)), counts(2, 0, 9)),
            UnreadAfter::Ready {
                counts: counts(2, 0, 6)
            }
        );
    }

    #[test]
    fn a_held_badge_rise_holds_the_whole_capture() {
        let cached = Some(counts(1, 0, 3));

        assert_eq!(
            hold_unread_increase(cached, counts(2, 0, 4)),
            UnreadAfter::Held { cached }
        );
        assert_eq!(
            hold_unread_increase(cached, counts(1, 1, 3)),
            UnreadAfter::Held { cached }
        );
    }
}

#[cfg(test)]
mod ephemeral_tests {
    use super::ephemeral_frame_from_raw;
    use std::collections::HashSet;
    use uuid::Uuid;

    fn allowlist() -> HashSet<String> {
        ["m.typing", "m.receipt"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn allowlisted_type_is_forwarded_with_its_raw_content() {
        let account_id = Uuid::new_v4();
        let raw = serde_json::json!({
            "type": "m.typing",
            "content": { "user_ids": ["@alice:localhost"] },
        });
        let expected_content = raw["content"].clone();
        let frame = ephemeral_frame_from_raw(account_id, Some("!r:localhost"), raw, &allowlist())
            .expect("m.typing is allowlisted");
        assert_eq!(frame.account_id, account_id);
        assert_eq!(frame.room_id.as_deref(), Some("!r:localhost"));
        assert_eq!(frame.event_type, "m.typing");
        assert_eq!(frame.content, expected_content);
    }

    #[test]
    fn non_allowlisted_type_is_dropped() {
        let raw = serde_json::json!({
            "type": "m.presence",
            "content": { "presence": "online" },
        });
        assert!(ephemeral_frame_from_raw(Uuid::new_v4(), None, raw, &allowlist()).is_none());
    }

    #[test]
    fn empty_allowlist_drops_everything() {
        let raw = serde_json::json!({
            "type": "m.typing",
            "content": { "user_ids": [] },
        });
        assert!(ephemeral_frame_from_raw(
            Uuid::new_v4(),
            Some("!r:localhost"),
            raw,
            &HashSet::new()
        )
        .is_none());
    }

    #[test]
    fn missing_type_or_content_is_dropped() {
        let allow = allowlist();
        // No `type` defaults to "unknown" (matching persist_account_data's
        // convention), which then fails the allowlist check rather than
        // bailing early — same end result, different code path.
        let no_type = serde_json::json!({ "content": {} });
        assert!(ephemeral_frame_from_raw(Uuid::new_v4(), None, no_type, &allow).is_none());

        let no_content = serde_json::json!({ "type": "m.typing" });
        assert!(ephemeral_frame_from_raw(Uuid::new_v4(), None, no_content, &allow).is_none());
    }

    #[test]
    fn m_presence_in_config_is_never_reachable_via_the_room_scoped_helper() {
        // ephemeral_frame_from_raw itself has no opinion on presence — this
        // documents the *actual* gap (finding: forward_ephemeral_event is
        // only ever registered for room-scoped ephemeral events, so no raw
        // presence JSON ever reaches this function in production, regardless
        // of the allowlist). If m.presence is allowlisted, this helper alone
        // would happily build a frame for it — the real fix is the run_account
        // registration warning, not a change here.
        let raw = serde_json::json!({ "type": "m.presence", "content": { "presence": "online" } });
        let allow: HashSet<String> = ["m.presence".to_owned()].into_iter().collect();
        assert!(ephemeral_frame_from_raw(Uuid::new_v4(), None, raw, &allow).is_some());
    }
}

#[cfg(test)]
mod upstream_reconcile_tests {
    use std::collections::HashSet;
    use std::sync::Mutex;

    use matrix_sdk::ruma::{OwnedRoomId, RoomId};
    use uuid::Uuid;

    use super::{
        apply_gone_upstream_refresh, probe_proves_room_absent, probe_verdict,
        unread_suppression_reason, ProbeVerdict,
    };

    /// A healthy joined room is never suppressed — the whole point of the guard
    /// is that it fires only for rooms whose counts can no longer be corrected.
    #[test]
    fn a_healthy_room_is_not_suppressed() {
        assert!(unread_suppression_reason(false, false).is_none());
    }

    /// Both conditions suppress on their own, and the absent-upstream reason wins
    /// when a room is somehow both (the more specific fact about why nothing can
    /// reach it).
    #[test]
    fn absent_or_tombstoned_suppresses() {
        assert_eq!(
            unread_suppression_reason(true, false),
            Some("room is absent upstream")
        );
        assert_eq!(
            unread_suppression_reason(false, true),
            Some("room has been tombstoned")
        );
        assert_eq!(
            unread_suppression_reason(true, true),
            Some("room is absent upstream")
        );
    }

    /// Only a client rejection settles a room as absent.
    #[test]
    fn client_rejections_prove_a_room_absent() {
        assert!(probe_proves_room_absent(Some(403)));
        assert!(probe_proves_room_absent(Some(404)));
    }

    /// A homeserver that fails rather than answers proves nothing. This is the
    /// case that matters most: Synapse reports its own internal errors with the
    /// same `M_UNKNOWN` errcode a purged room produces, so a 500 during an
    /// outage must not mark every probed room gone.
    #[test]
    fn server_failures_and_transport_errors_prove_nothing() {
        assert!(!probe_proves_room_absent(Some(500)));
        assert!(!probe_proves_room_absent(Some(502)));
        assert!(!probe_proves_room_absent(Some(429)));
        assert!(!probe_proves_room_absent(None));
    }

    /// A success is not a rejection, however the caller reports it.
    #[test]
    fn success_statuses_prove_nothing() {
        assert!(!probe_proves_room_absent(Some(200)));
    }

    /// "It answered" and "we could not tell" are different facts, and only the
    /// first is evidence. The two-outcome version of this code collapsed them
    /// into one `bool` and cleared a genuine suspicion on any 5xx.
    #[test]
    fn an_inconclusive_probe_is_not_a_success() {
        let failed: Result<(), ()> = Err(());
        for status in [Some(500), Some(502), Some(429), None] {
            assert_eq!(
                probe_verdict(&failed, status),
                ProbeVerdict::Inconclusive,
                "status {status:?} proves nothing and must not read as reachable"
            );
        }
    }

    /// Only a client rejection settles a room as absent.
    #[test]
    fn a_client_rejection_settles_the_room_absent() {
        let failed: Result<(), ()> = Err(());
        assert_eq!(probe_verdict(&failed, Some(403)), ProbeVerdict::Absent);
        assert_eq!(probe_verdict(&failed, Some(404)), ProbeVerdict::Absent);
    }

    fn room(id: &str) -> OwnedRoomId {
        RoomId::parse(id).expect("test room id")
    }

    /// A failed re-read is not evidence that nothing is gone.
    ///
    /// The set is replaced on every re-sweep, so a store error that produced an
    /// empty set here would un-suppress every confirmed room on one transient
    /// pool timeout — and the sweep that runs immediately after would write each
    /// purged room's stale non-zero snapshot back and broadcast it, restoring
    /// the frozen badge ADR 0090 exists to clear for a whole re-sweep window.
    #[test]
    fn a_failed_refresh_keeps_the_previous_gone_set() {
        let gone: Mutex<HashSet<OwnedRoomId>> =
            Mutex::new(HashSet::from([room("!purged:localhost")]));

        apply_gone_upstream_refresh(
            &gone,
            Uuid::new_v4(),
            Err(axon_store::StoreError::EmbeddedMigration(
                "pool timeout".to_owned(),
            )),
        );

        assert_eq!(
            *gone.lock().unwrap(),
            HashSet::from([room("!purged:localhost")]),
            "a read that failed must not be read as an empty verdict set"
        );
    }

    /// A successful re-read *does* replace it — including with an empty set,
    /// which is how a recovered room stops being suppressed without a restart.
    #[test]
    fn a_successful_refresh_replaces_the_gone_set() {
        let gone: Mutex<HashSet<OwnedRoomId>> =
            Mutex::new(HashSet::from([room("!recovered:localhost")]));

        apply_gone_upstream_refresh(&gone, Uuid::new_v4(), Ok(HashSet::new()));

        assert!(
            gone.lock().unwrap().is_empty(),
            "clearing a room's row must un-suppress it in the same window"
        );
    }

    /// A served room clears its suspicion, and the status carried alongside a
    /// success never overrides that.
    #[test]
    fn a_served_room_is_reachable() {
        let served: Result<(), ()> = Ok(());
        assert_eq!(probe_verdict(&served, None), ProbeVerdict::Reachable);
        assert_eq!(probe_verdict(&served, Some(200)), ProbeVerdict::Reachable);
        assert_eq!(
            probe_verdict(&served, Some(404)),
            ProbeVerdict::Reachable,
            "the outcome decides, not a stray status"
        );
    }
}

/// Probe-classification tests that drive the real loop against a stand-in
/// homeserver (ADR 0090).
///
/// The three-way verdict is unit-tested above, but the bug that motivated it was
/// in the *branch consuming it*, not the predicate — so these run
/// [`reconcile_upstream_rooms`] end to end against an axum loopback server and
/// assert what happened to the durable row. DB-gated like the rest of the
/// store-touching tests.
#[cfg(test)]
mod reconcile_loop_tests {
    use std::net::SocketAddr;

    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;

    /// Serve `router` on an ephemeral loopback port, mirroring `discovery.rs`'s
    /// harness. The task lives for the duration of the test process.
    async fn serve(router: Router) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        addr
    }

    /// A homeserver that answers `status` to the probe.
    ///
    /// A fallback rather than a route for the state endpoint: ruma sends the
    /// empty `state_key` as a trailing empty path segment
    /// (`…/state/m.room.create/`), which an obvious `{state_key}` pattern does
    /// not match — the router would 404 on its own and every test would read as
    /// a client rejection no matter what it configured. Answering everything
    /// keeps the stand-in honest about the one thing it is standing in for.
    ///
    /// `restore_session`'s account-data read is excepted and always 404s, which
    /// is what a homeserver says for account data that was never set; letting it
    /// fall through would hand the client a room-create body for it.
    fn state_router(status: StatusCode, body: serde_json::Value) -> Router {
        Router::new()
            .route(
                "/_matrix/client/v3/user/{user_id}/account_data/{event_type}",
                get(|| async {
                    (
                        StatusCode::NOT_FOUND,
                        Json(json!({ "errcode": "M_NOT_FOUND", "error": "not set" })),
                    )
                }),
            )
            .fallback(move || {
                let body = body.clone();
                async move { (status, Json(body)) }
            })
    }

    /// A client that will actually *send* the probe.
    ///
    /// The session restore is load-bearing, not ceremony: the room-state
    /// endpoint requires authentication, so an anonymous client fails locally
    /// with "no access token provided" and never opens a connection. That error
    /// carries no status, so it classifies as `Inconclusive` — which is the
    /// verdict two of these tests are asserting, and they would pass without the
    /// homeserver being consulted at all.
    async fn client_for(addr: SocketAddr) -> Client {
        use matrix_sdk::authentication::matrix::MatrixSession;
        use matrix_sdk::store::RoomLoadSettings;
        use matrix_sdk::{SessionMeta, SessionTokens};

        let client = Client::builder()
            .homeserver_url(format!("http://{addr}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            // Retry is disabled for the same reason the session is restored: with
            // it on, matrix-sdk retries a 5xx until `UPSTREAM_PROBE_TIMEOUT`
            // elapses, so the loop takes the *timeout* arm and the inconclusive
            // branch under test is never reached. That version of this test
            // passed against the two-outcome bug it exists to catch, and took 15
            // seconds to do it.
            .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
            .build()
            .await
            .expect("client against the stand-in homeserver");
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SessionMeta {
                        user_id: matrix_sdk::ruma::UserId::parse("@probe:localhost")
                            .expect("test user id"),
                        device_id: "PROBEDEV".into(),
                    },
                    tokens: SessionTokens {
                        access_token: "probe-token".to_owned(),
                        refresh_token: None,
                    },
                },
                RoomLoadSettings::default(),
            )
            .await
            .expect("restore a session so the probe is actually sent");
        client
    }

    async fn test_store() -> Store {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
        Store::connect(&url, 5).await.expect("connect + migrate")
    }

    /// The probe honours the homeserver gate (ADR 0122) without waiting on it,
    /// since it runs on the unread watcher's tick: with the breaker open, a
    /// reconcile pass returns at once, sends nothing, and the room stays suspect.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_shut_homeserver_gate_sends_no_probe() {
        let store = test_store().await;
        let account = store
            .upsert_account(
                &format!("@probe-gate-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account");
        let account_id = account.account_id;
        let room_id = format!("!gated-{}:localhost", Uuid::new_v4());
        store
            .flag_room_upstream_suspect(account_id, &room_id, "M_FORBIDDEN")
            .await
            .expect("flag suspect");

        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        let router = state_router(
            StatusCode::NOT_FOUND,
            json!({ "errcode": "M_NOT_FOUND", "error": "unknown room" }),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                if request.uri().path().contains("/state/") {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                next.run(request)
            },
        ));
        let client = client_for(serve(router).await).await;
        let gate = HomeserverGate::for_test();
        gate.open_for_test();

        tokio::time::timeout(
            Duration::from_secs(5),
            reconcile_upstream_rooms(
                &client,
                &gate,
                &store,
                account_id,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("the pass must not wait for the gate");
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            store
                .suspect_upstream_rooms(account_id)
                .await
                .expect("suspects"),
            vec![room_id],
        );
    }

    /// A homeserver that fails rather than answers must **delay** a verdict, not
    /// erase the suspicion.
    ///
    /// This is the case the two-outcome version got wrong: `502` is not a client
    /// rejection, so it was classified "not absent", fell into the same branch as
    /// a success, and cleared the row — dropping a genuinely purged room out of
    /// `suspect_upstream_rooms`, which is the only queue that gets re-probed.
    /// Reverting to that behaviour fails this test.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn an_inconclusive_probe_leaves_the_room_suspect() {
        let store = test_store().await;
        let account = store
            .upsert_account(
                &format!("@probe-502-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account");
        let account_id = account.account_id;
        let room_id = format!("!inconclusive-{}:localhost", Uuid::new_v4());

        store
            .flag_room_upstream_suspect(account_id, &room_id, "M_FORBIDDEN")
            .await
            .expect("flag suspect");

        let addr = serve(state_router(
            StatusCode::BAD_GATEWAY,
            json!({ "errcode": "M_UNKNOWN", "error": "bad gateway" }),
        ))
        .await;
        reconcile_upstream_rooms(
            &client_for(addr).await,
            &HomeserverGate::for_test(),
            &store,
            account_id,
            &CancellationToken::new(),
        )
        .await;

        assert_eq!(
            store
                .suspect_upstream_rooms(account_id)
                .await
                .expect("suspects"),
            vec![room_id.clone()],
            "an outage delays the verdict; it must not erase the suspicion"
        );
        assert!(
            store
                .rooms_gone_upstream(account_id)
                .await
                .expect("gone")
                .is_empty(),
            "nor does it fabricate one"
        );
    }

    /// A client rejection is the only thing that settles a room as absent.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_rejected_probe_settles_the_room_absent() {
        let store = test_store().await;
        let account = store
            .upsert_account(
                &format!("@probe-404-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account");
        let account_id = account.account_id;
        let room_id = format!("!purged-{}:localhost", Uuid::new_v4());

        store
            .flag_room_upstream_suspect(account_id, &room_id, "M_FORBIDDEN")
            .await
            .expect("flag suspect");

        let addr = serve(state_router(
            StatusCode::NOT_FOUND,
            json!({ "errcode": "M_NOT_FOUND", "error": "unknown room" }),
        ))
        .await;
        reconcile_upstream_rooms(
            &client_for(addr).await,
            &HomeserverGate::for_test(),
            &store,
            account_id,
            &CancellationToken::new(),
        )
        .await;

        assert!(
            store
                .rooms_gone_upstream(account_id)
                .await
                .expect("gone")
                .contains(&room_id),
            "a 404 proves the homeserver does not serve the room"
        );
    }

    /// A served room clears its suspicion — the recovery path ADR 0090 promises.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn a_served_room_clears_its_suspicion() {
        let store = test_store().await;
        let account = store
            .upsert_account(
                &format!("@probe-200-{}:localhost", Uuid::new_v4()),
                "https://hs.example.org",
            )
            .await
            .expect("account");
        let account_id = account.account_id;
        let room_id = format!("!alive-{}:localhost", Uuid::new_v4());

        store
            .flag_room_upstream_suspect(account_id, &room_id, "M_FORBIDDEN")
            .await
            .expect("flag suspect");

        let addr = serve(state_router(
            StatusCode::OK,
            json!({ "room_version": "10", "creator": "@alice:localhost" }),
        ))
        .await;
        reconcile_upstream_rooms(
            &client_for(addr).await,
            &HomeserverGate::for_test(),
            &store,
            account_id,
            &CancellationToken::new(),
        )
        .await;

        assert!(
            store
                .suspect_upstream_rooms(account_id)
                .await
                .expect("suspects")
                .is_empty(),
            "a room that answers is no longer suspect"
        );
        assert!(
            store
                .rooms_gone_upstream(account_id)
                .await
                .expect("gone")
                .is_empty(),
            "and is certainly not gone"
        );
    }
}

#[cfg(test)]
mod pending_receipt_tests {
    use std::cell::RefCell;

    use super::{
        check_fall, counted_from_read_position, pending_receipts_stale, Fall, ReceiptEvidence,
        ReceiptState, UnreadCountsSnapshot,
    };

    /// Canned answers, plus a log of what was asked, so a test can assert both
    /// the verdict and that the store is not consulted when the chunk check
    /// already failed.
    struct FakeEvidence {
        in_chunk: bool,
        all_precede: bool,
        asked: RefCell<Vec<String>>,
    }

    impl FakeEvidence {
        fn new(in_chunk: bool, all_precede: bool) -> Self {
            Self {
                in_chunk,
                all_precede,
                asked: RefCell::default(),
            }
        }
    }

    impl ReceiptEvidence for FakeEvidence {
        async fn in_chunk(&self, event_id: &str) -> bool {
            self.asked.borrow_mut().push(format!("in_chunk {event_id}"));
            self.in_chunk
        }

        async fn all_precede(&self, anchor: &str, candidates: &[String]) -> bool {
            self.asked
                .borrow_mut()
                .push(format!("all_precede {anchor} {}", candidates.join(",")));
            self.all_precede
        }

        async fn oldest_in_chunk(&self) -> Option<String> {
            Some("$oldest".to_owned())
        }
    }

    /// A chunk loaded during the check makes matrix-sdk recount, and then
    /// neither answer is about the counts that fell.
    #[tokio::test]
    async fn a_fall_is_outdated_once_the_counts_have_moved_on() {
        let seen = (
            UnreadCountsSnapshot::new(0, 0, 1),
            receipts(Some("$active")),
        );
        let recounted = (UnreadCountsSnapshot::new(0, 0, 4), seen.1.clone());
        let not_counted = Fall::NotCounted {
            oldest: Some("$oldest".to_owned()),
        };
        for (in_chunk, unchanged) in [(true, Fall::Counted), (false, not_counted)] {
            let evidence = FakeEvidence::new(in_chunk, false);
            let fall = check_fall(&evidence, &seen, || seen.clone()).await;
            assert_eq!(fall, unchanged);
            let fall = check_fall(&evidence, &seen, || recounted.clone()).await;
            assert_eq!(fall, Fall::Outdated);
        }
    }

    fn receipts(active: Option<&str>) -> ReceiptState {
        ReceiptState {
            active: active.map(str::to_owned),
            pending: vec!["$stale".to_owned()],
        }
    }

    #[tokio::test]
    async fn releases_when_anchor_is_in_chunk_and_pending_precede() {
        let evidence = FakeEvidence::new(true, true);
        assert!(pending_receipts_stale(&evidence, &receipts(Some("$active"))).await);
        assert_eq!(
            *evidence.asked.borrow(),
            ["in_chunk $active", "all_precede $active $stale"]
        );
    }

    /// The review case on PR 508: matrix-sdk kept a `latest_active` whose event
    /// is not in the chunk, so its counts are the fallback recount and a stale
    /// pending receipt must not release them.
    #[tokio::test]
    async fn holds_when_anchor_is_not_in_chunk() {
        let evidence = FakeEvidence::new(false, true);
        assert!(!pending_receipts_stale(&evidence, &receipts(Some("$active"))).await);
        assert_eq!(*evidence.asked.borrow(), ["in_chunk $active"]);
    }

    #[tokio::test]
    async fn holds_when_a_pending_receipt_may_be_newer() {
        let evidence = FakeEvidence::new(true, false);
        assert!(!pending_receipts_stale(&evidence, &receipts(Some("$active"))).await);
    }

    #[tokio::test]
    async fn holds_without_an_active_receipt() {
        let evidence = FakeEvidence::new(true, true);
        assert!(!pending_receipts_stale(&evidence, &receipts(None)).await);
        assert!(evidence.asked.borrow().is_empty());
    }

    /// Unmatched receipts make no difference: they could only lower the counts
    /// further, or be stale.
    #[tokio::test]
    async fn counts_start_at_a_read_position_in_chunk() {
        for (in_chunk, active, counted) in [
            (true, Some("$active"), true),
            (false, Some("$active"), false),
            (true, None, false),
        ] {
            let evidence = FakeEvidence::new(in_chunk, true);
            for receipts in [
                receipts(active),
                ReceiptState {
                    pending: Vec::new(),
                    ..receipts(active)
                },
            ] {
                let answer = counted_from_read_position(&evidence, &receipts).await;
                assert_eq!(answer, counted, "in_chunk {in_chunk}, {receipts:?}");
            }
        }
    }
}

#[cfg(test)]
mod purge_ingestion_tests {
    use super::*;
    use axum::{extract::Request, response::IntoResponse, Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{SessionMeta, SessionTokens};
    use serde_json::json;

    /// Real Sliding Sync updates the SDK room to Left or Banned before dispatch. Force
    /// both Axon handler orders, and run cleanup between them in the state-first
    /// case, so the test also catches late writes after all metadata is gone.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn sliding_sync_departure_purges_both_handler_orders() {
        let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        for departure in ["leave", "ban"] {
            for (purge_on_leave, state_first) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let user = format!("@purge-{}:localhost", Uuid::new_v4());
                let account = store
                    .upsert_account(&user, "http://localhost")
                    .await
                    .unwrap();
                let room_id: OwnedRoomId = format!("!purge-{}:localhost", Uuid::new_v4())
                    .parse()
                    .unwrap();
                let member = |membership: &str, id: &str, ts: u64| {
                    json!({
                        "type":"m.room.member", "state_key":user, "sender":user,
                        "event_id":id, "origin_server_ts":ts, "content":{"membership":membership}
                    })
                };
                let message = |id: &str, ts: u64| {
                    json!({
                        "type":"m.room.message", "sender":user, "event_id":id,
                        "origin_server_ts":ts, "content":{"msgtype":"m.text","body":"fixture"}
                    })
                };
                let responses =
                    Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                        json!({"pos":"1","lists":{},"rooms":{(room_id.as_str()):{
                            "initial":true,"required_state":[member("join","$join",1)],
                            "timeline":[member("join","$join",1),message("$old",2)]
                        }}}),
                        json!({"pos":"2","lists":{},"rooms":{(room_id.as_str()):{
                            "required_state":[member(departure,"$departure",3)],
                            "timeline":[member(departure,"$departure",3),message("$trailing",4)]
                        }}}),
                    ])));
                let app = Router::new().fallback(move |request: Request| {
                    let responses = responses.clone();
                    async move {
                        if request.method() == axum::http::Method::POST
                            && request.uri().path().ends_with("/sync")
                        {
                            Json(
                                responses
                                    .lock()
                                    .unwrap()
                                    .pop_front()
                                    .expect("two sync requests"),
                            )
                            .into_response()
                        } else {
                            (
                                axum::http::StatusCode::NOT_FOUND,
                                Json(json!({"errcode":"M_NOT_FOUND","error":"fixture"})),
                            )
                                .into_response()
                        }
                    }
                });
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                let client = Client::builder()
                    .homeserver_url(format!("http://{address}"))
                    .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
                    .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
                    .build()
                    .await
                    .unwrap();
                client
                    .matrix_auth()
                    .restore_session(
                        MatrixSession {
                            meta: SessionMeta {
                                user_id: user.parse().unwrap(),
                                device_id: "PURGETEST".into(),
                            },
                            tokens: SessionTokens {
                                access_token: "fixture-token".to_owned(),
                                refresh_token: None,
                            },
                        },
                        RoomLoadSettings::default(),
                    )
                    .await
                    .unwrap();
                let (live_tx, _) = broadcast::channel(8);
                let room_details = crate::room_details::RoomDetailsChanges::new(
                    account.account_id,
                    live_tx.clone(),
                );
                let (state_redaction_tx, _) = tokio::sync::mpsc::channel(32);
                client.add_event_handler_context(PersistContext {
                    ingestion: crate::client::IngestionClient::sdk_only(
                        &client,
                        account.account_id,
                    ),
                    store: store.clone(),
                    account_id: account.account_id,
                    live_tx,
                    index: None,
                    local_user_id: Arc::from(user.as_str()),
                    purge_on_leave,
                    state_redaction_tx,
                    room_details,
                    gaps: None,
                });
                client.add_event_handler(
                    move |ev: AnySyncTimelineEvent,
                          room: Room,
                          raw: RawEvent,
                          Ctx(ctx): Ctx<PersistContext>| async move {
                        let value: serde_json::Value = serde_json::from_str(raw.get()).unwrap();
                        let state: Option<AnySyncStateEvent> = value
                            .get("state_key")
                            .and_then(|_| serde_json::from_value(value.clone()).ok());
                        if value["content"]["membership"] == departure {
                            assert_eq!(
                                room.state(),
                                if departure == "ban" {
                                    RoomState::Banned
                                } else {
                                    RoomState::Left
                                },
                                "SDK applies membership before dispatch"
                            );
                        }
                        if state_first {
                            if let Some(state) = state {
                                persist_room_state_event(
                                    state,
                                    room.clone(),
                                    RawEvent(raw.0.clone()),
                                    Ctx(ctx.clone()),
                                )
                                .await;
                                if value["content"]["membership"] == departure && ctx.purge_on_leave
                                {
                                    ctx.store.retry_room_purges().await.unwrap();
                                }
                            }
                            persist_timeline_event(ev, room, raw, None, Vec::new(), Ctx(ctx)).await;
                        } else {
                            persist_timeline_event(
                                ev,
                                room.clone(),
                                RawEvent(raw.0.clone()),
                                None,
                                Vec::new(),
                                Ctx(ctx.clone()),
                            )
                            .await;
                            if let Some(state) = state {
                                persist_room_state_event(state, room, raw, Ctx(ctx)).await;
                            }
                        }
                    },
                );
                let sync = client
                    .sliding_sync("purge-test")
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                sync.add_room_subscriptions(&[&room_id], None, false);
                tokio::time::timeout(Duration::from_secs(10), sync.sync_once())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(store
                    .get_event(account.account_id, "$old")
                    .await
                    .unwrap()
                    .is_some());
                // Remove the ingestion obligation to prove cleanup queues a
                // fresh search removal for the pre-leave message.
                sqlx_core::query::query("DELETE FROM search_outbox WHERE account_id = $1")
                    .bind(account.account_id)
                    .execute(store.pool())
                    .await
                    .unwrap();
                store
                    .save_room_backfill(
                        account.account_id,
                        room_id.as_str(),
                        Some(("old-token", None)),
                        true,
                        1,
                        axon_store::PageSpeed::Fast,
                    )
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), sync.sync_once())
                    .await
                    .unwrap()
                    .unwrap();
                store.retry_room_purges().await.unwrap();
                for event in ["$old", "$departure", "$trailing"] {
                    assert_eq!(
                        store
                            .get_event(account.account_id, event)
                            .await
                            .unwrap()
                            .is_none(),
                        purge_on_leave
                    );
                }
                assert_eq!(
                    store
                        .room_state(account.account_id, room_id.as_str(), "m.room.member", &user)
                        .await
                        .unwrap()
                        .is_none(),
                    purge_on_leave
                );
                assert_eq!(
                    store
                        .get_room_backfill(account.account_id, room_id.as_str())
                        .await
                        .unwrap()
                        .is_none(),
                    purge_on_leave
                );
                for table in ["room_summaries", "room_purge_intents"] {
                    let count: i64 = sqlx_core::query_scalar::query_scalar(&format!(
                        "SELECT count(*) FROM {table} WHERE account_id = $1 AND room_id = $2"
                    ))
                    .bind(account.account_id)
                    .bind(room_id.as_str())
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
                    assert_eq!(
                        count,
                        if !purge_on_leave && table == "room_summaries" {
                            1
                        } else {
                            0
                        }
                    );
                }
                let removal:bool = sqlx_core::query_scalar::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM search_outbox WHERE account_id = $1 AND event_id = '$old')")
                    .bind(account.account_id).fetch_one(store.pool()).await.unwrap();
                assert_eq!(removal, purge_on_leave, "cleanup enqueues search removal");
                store.delete_account_row(account.account_id).await.unwrap();
                server.abort();
            }
        }
    }
}

/// #949: [`persist_live_event`] rechecks a stored UTD and skips every other event.
/// Switching that function to [`UtdCheck::Known`], or dropping the attempt,
/// fails here under `cargo test`, without Postgres or a megolm session.
/// These tests do not call [`persist_timeline_event`] (#1220).
#[cfg(test)]
mod persisted_utd_recheck_tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axon_core::{LiveFrame, UtdReason, UtdReasonKind};
    use matrix_sdk::deserialized_responses::{AlgorithmInfo, EncryptionInfo, VerificationState};
    use matrix_sdk::ruma::events::AnySyncTimelineEvent;
    use matrix_sdk::ruma::user_id;
    use serde_json::{json, Value};
    use tokio::sync::broadcast;
    use uuid::Uuid;

    use super::{persist_live_event, Ingest, PersistedUtdRecheck, TimelineWrite};
    use crate::redecrypt::Attempt;
    use axon_store::{
        EventCiphertext, EventCrypto, NewEvent, PendingUtd, StoreError, TimelineWriteOutcome,
        UpsertedEvent,
    };

    struct Log {
        stored: Vec<String>,
        /// Event id, and whether that row was already stored when the attempt ran.
        attempts: Vec<(String, bool)>,
        ciphertext: Vec<String>,
        /// Event id and the `sender_trust` the crypto row carried in.
        crypto_trust: Vec<(String, Option<String>)>,
        /// Event id, and how many live frames were already sent.
        poll_lookups: Vec<(String, usize)>,
    }

    struct FakeRows {
        log: Arc<Mutex<Log>>,
        fail: bool,
        fail_crypto: bool,
        /// What a successful crypto upsert reports as the stored verdict.
        stored_trust: Option<String>,
    }

    impl TimelineWrite for FakeRows {
        async fn upsert_event_outcome(
            &self,
            ev: &NewEvent<'_>,
            _backfilled_at: Option<i64>,
        ) -> Result<TimelineWriteOutcome, StoreError> {
            if self.fail {
                return Err(StoreError::Sqlx(sqlx_core::Error::PoolClosed));
            }
            self.log
                .lock()
                .expect("log")
                .stored
                .push(ev.event_id.to_owned());
            Ok(TimelineWriteOutcome::Stored(
                UpsertedEvent {
                    id: 7,
                    arrival_order: 7,
                    created: true,
                },
                None,
            ))
        }

        async fn insert_event_ciphertext(
            &self,
            row: &EventCiphertext<'_>,
        ) -> Result<(), StoreError> {
            self.log
                .lock()
                .expect("log")
                .ciphertext
                .push(row.event_id.to_owned());
            Ok(())
        }

        async fn upsert_decrypted_event(
            &self,
            ev: &NewEvent<'_>,
            backfilled_at: Option<i64>,
            row: &EventCrypto<'_>,
        ) -> Result<TimelineWriteOutcome, StoreError> {
            if self.fail_crypto {
                return Err(StoreError::Sqlx(sqlx_core::Error::PoolClosed));
            }
            let TimelineWriteOutcome::Stored(outcome, _) =
                self.upsert_event_outcome(ev, backfilled_at).await?
            else {
                unreachable!()
            };
            self.log
                .lock()
                .expect("log")
                .crypto_trust
                .push((row.event_id.to_owned(), row.sender_trust.map(str::to_owned)));
            Ok(TimelineWriteOutcome::Stored(
                outcome,
                self.stored_trust.clone(),
            ))
        }

        async fn publish_affected_polls(
            &self,
            live_tx: &broadcast::Sender<LiveFrame>,
            _account_id: Uuid,
            event_id: &str,
        ) {
            let mut log = self.log.lock().expect("log");
            log.poll_lookups.push((event_id.to_owned(), live_tx.len()));
        }
    }

    struct CountingRecheck {
        log: Arc<Mutex<Log>>,
        outcome: Attempt,
    }

    #[async_trait]
    impl PersistedUtdRecheck for CountingRecheck {
        async fn recheck(&self, row: &PendingUtd) -> Attempt {
            let mut log = self.log.lock().expect("log");
            let stored = log.stored.iter().any(|id| id == &row.event_id);
            log.attempts.push((row.event_id.clone(), stored));
            self.outcome.clone()
        }
    }

    fn message(id: &str) -> Value {
        json!({
            "type": "m.room.message",
            "sender": "@alice:example.org",
            "event_id": id,
            "origin_server_ts": 1_700_000_000_000_u64,
            "content": {"msgtype": "m.text", "body": "hello"}
        })
    }

    fn encrypted(id: &str) -> Value {
        json!({
            "type": "m.room.encrypted",
            "sender": "@alice:example.org",
            "event_id": id,
            "origin_server_ts": 1_700_000_000_000_u64,
            "content": {
                "algorithm": "m.megolm.v1.aes-sha2",
                "ciphertext": "cipher",
                "sender_key": "key",
                "device_id": "DEV",
                "session_id": "session-abc"
            }
        })
    }

    struct Drive {
        fail_row: bool,
        fail_crypto: bool,
        stored_trust: Option<String>,
        enc_info: Option<EncryptionInfo>,
        notifies: bool,
    }

    fn plain(fail_row: bool) -> Drive {
        Drive {
            fail_row,
            fail_crypto: false,
            stored_trust: None,
            enc_info: None,
            notifies: false,
        }
    }

    /// A verified Olm decryption, so `crypto_meta` yields `sender_trust =
    /// "verified"`. The frame must carry the store's return value instead.
    fn verified_olm() -> EncryptionInfo {
        EncryptionInfo {
            sender: user_id!("@alice:example.org").to_owned(),
            sender_device: None,
            forwarder: None,
            algorithm_info: AlgorithmInfo::OlmV1Curve25519AesSha2 {
                curve25519_public_key_base64: "curve".to_owned(),
            },
            verification_state: VerificationState::Verified,
        }
    }

    struct Observed {
        log: Log,
        frame: Option<axon_core::LiveEvent>,
        update: Option<axon_core::EventDecryptedFrame>,
        failed: bool,
    }

    async fn observe(raw: Value, outcome: Attempt, drive: Drive) -> Observed {
        let log = Arc::new(Mutex::new(Log {
            stored: Vec::new(),
            attempts: Vec::new(),
            ciphertext: Vec::new(),
            crypto_trust: Vec::new(),
            poll_lookups: Vec::new(),
        }));
        let rows = FakeRows {
            log: Arc::clone(&log),
            fail: drive.fail_row,
            fail_crypto: drive.fail_crypto,
            stored_trust: drive.stored_trust,
        };
        let recheck = CountingRecheck {
            log: Arc::clone(&log),
            outcome,
        };
        let (live_tx, mut rx) = broadcast::channel(4);
        let ev: AnySyncTimelineEvent = serde_json::from_value(raw.clone()).expect("event");
        let result = persist_live_event(
            &Ingest {
                backfilled_at: None,
                account_id: Uuid::nil(),
                rows: &rows,
                bridge_store: None,
                live_tx: &live_tx,
                index: None,
                notifies: drive.notifies,
            },
            &ev,
            raw,
            "!room:example.org",
            drive.enc_info.as_ref(),
            &recheck,
        )
        .await;
        let frame = match rx.try_recv() {
            Ok(LiveFrame::Timeline(event)) => Some(event),
            Ok(other) => panic!("unexpected live frame: {other:?}"),
            Err(broadcast::error::TryRecvError::Empty) => None,
            Err(err) => panic!("receive live frame: {err}"),
        };
        let update = match rx.try_recv() {
            Ok(LiveFrame::EventDecrypted(update)) => Some(update),
            Ok(other) => panic!("unexpected live frame: {other:?}"),
            Err(broadcast::error::TryRecvError::Empty) => None,
            Err(err) => panic!("receive update: {err}"),
        };
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let log = log.lock().expect("log");
        Observed {
            log: Log {
                stored: log.stored.clone(),
                attempts: log.attempts.clone(),
                ciphertext: log.ciphertext.clone(),
                crypto_trust: log.crypto_trust.clone(),
                poll_lookups: log.poll_lookups.clone(),
            },
            frame,
            update,
            failed: result.is_err(),
        }
    }

    #[tokio::test]
    async fn a_persisted_utd_is_rechecked_once() {
        let observed = observe(
            encrypted("$utd:example.org"),
            Attempt::StillUtd(UtdReason::new(UtdReasonKind::MissingKey)),
            plain(false),
        )
        .await;
        assert!(!observed.failed);
        assert_eq!(observed.log.stored, ["$utd:example.org"]);
        assert_eq!(observed.log.ciphertext, ["$utd:example.org"]);
        assert!(observed.log.crypto_trust.is_empty());
        assert_eq!(
            observed.log.attempts,
            [("$utd:example.org".to_owned(), true)],
            "the one attempt runs after the row is stored"
        );
        let frame = observed.frame.expect("live frame");
        assert_eq!(frame.event_id, "$utd:example.org");
        assert_eq!(frame.event_type, "m.room.encrypted");
        assert!(frame.content.is_none());
        assert_eq!(
            frame.utd_reason,
            Some(UtdReason::new(UtdReasonKind::MissingKey))
        );
        assert!(observed.update.is_none());
    }

    /// ADR 0155 section 6: a client shows a new poll's text until the lookup's
    /// `poll.changed` makes it read the poll, so that comes after the event.
    #[tokio::test]
    async fn events_that_may_affect_a_poll_are_looked_up_after_their_frames() {
        let missing = || Attempt::StillUtd(UtdReason::new(UtdReasonKind::MissingKey));
        let mut vote = message("$vote:example.org");
        vote["type"] = json!("org.matrix.msc3381.poll.response");
        vote["content"] = json!({
            "org.matrix.msc3381.poll.response": { "answers": ["a"] },
            "m.relates_to": { "rel_type": "m.reference", "event_id": "$poll" },
        });
        let observed = observe(vote, missing(), plain(false)).await;
        assert_eq!(
            observed.log.poll_lookups,
            [("$vote:example.org".to_owned(), 1)]
        );

        let mut sealed_vote = encrypted("$sealed:example.org");
        sealed_vote["content"]["m.relates_to"] =
            json!({ "rel_type": "m.reference", "event_id": "$poll" });
        let observed = observe(sealed_vote, missing(), plain(false)).await;
        assert_eq!(observed.log.poll_lookups.len(), 1);

        // Decrypted at once: it may be a poll, though its envelope cannot say so.
        let observed = observe(
            encrypted("$start:example.org"),
            Attempt::Decrypted(Some(7)),
            plain(false),
        )
        .await;
        assert_eq!(
            observed.log.poll_lookups,
            [("$start:example.org".to_owned(), 2)]
        );

        for ordinary in [message("$m:example.org"), encrypted("$utd:example.org")] {
            let observed = observe(ordinary, missing(), plain(false)).await;
            assert!(observed.log.poll_lookups.is_empty());
        }
    }

    #[tokio::test]
    async fn a_successful_live_recheck_announces_the_update_after_the_original() {
        let arrival_order = 7;
        let observed = observe(
            encrypted("$utd:example.org"),
            Attempt::Decrypted(Some(arrival_order)),
            plain(false),
        )
        .await;
        let original = observed.frame.expect("original timeline frame");
        let update = observed.update.expect("re-decryption update");
        assert!(original.content.is_none());
        assert_eq!(update.account_id, original.account_id);
        assert_eq!(update.room_id, original.room_id);
        assert_eq!(update.event_id, original.event_id);
        assert_eq!(update.arrival_order, original.arrival_order);
    }

    #[tokio::test]
    async fn a_live_recheck_that_did_not_write_emits_only_the_original() {
        let observed = observe(
            encrypted("$utd:example.org"),
            Attempt::Decrypted(None),
            plain(false),
        )
        .await;
        assert!(observed.frame.is_some());
        assert!(observed.update.is_none());
    }

    #[tokio::test]
    async fn a_persisted_message_is_not_rechecked() {
        let observed = observe(
            message("$msg:example.org"),
            Attempt::StillUtd(UtdReason::new(UtdReasonKind::MissingKey)),
            plain(false),
        )
        .await;
        assert!(!observed.failed);
        assert_eq!(observed.log.stored, ["$msg:example.org"]);
        assert!(
            observed.log.attempts.is_empty(),
            "a decrypted event must not be rechecked"
        );
        let frame = observed.frame.expect("live frame");
        assert_eq!(frame.event_type, "m.room.message");
        assert!(frame.utd_reason.is_none());
        assert!(frame.content.is_some());
    }

    #[tokio::test]
    async fn a_live_frame_carries_whether_the_event_notifies() {
        for notifies in [true, false] {
            let observed = observe(
                message("$msg:example.org"),
                Attempt::Failed,
                Drive {
                    notifies,
                    ..plain(false)
                },
            )
            .await;
            assert_eq!(observed.frame.expect("live frame").notifies, notifies);
        }
    }

    #[tokio::test]
    async fn a_failed_persist_is_not_rechecked() {
        let observed = observe(
            encrypted("$utd:example.org"),
            Attempt::StillUtd(UtdReason::new(UtdReasonKind::MissingKey)),
            plain(true),
        )
        .await;
        assert!(observed.failed);
        assert!(observed.log.stored.is_empty());
        assert!(observed.log.ciphertext.is_empty());
        assert!(observed.log.attempts.is_empty());
        assert!(observed.frame.is_none());
    }

    #[tokio::test]
    async fn a_decrypted_frame_carries_the_stored_trust() {
        let observed = observe(
            message("$msg:example.org"),
            Attempt::Decrypted(Some(7)),
            Drive {
                fail_row: false,
                fail_crypto: false,
                stored_trust: Some("kept".to_owned()),
                enc_info: Some(verified_olm()),
                notifies: false,
            },
        )
        .await;
        assert!(!observed.failed);
        assert!(observed.log.attempts.is_empty());
        assert!(observed.log.ciphertext.is_empty());
        assert_eq!(
            observed.log.crypto_trust,
            [("$msg:example.org".to_owned(), Some("verified".to_owned()))],
            "the crypto row carries the verdict derived from enc_info"
        );
        let frame = observed.frame.expect("live frame");
        assert_eq!(frame.sender_trust.as_deref(), Some("kept"));
        assert!(frame.utd_reason.is_none());
    }

    #[tokio::test]
    async fn a_failed_crypto_sibling_rolls_back_and_suppresses_the_frame() {
        let observed = observe(
            message("$msg:example.org"),
            Attempt::Decrypted(Some(7)),
            Drive {
                fail_row: false,
                fail_crypto: true,
                stored_trust: Some("kept".to_owned()),
                enc_info: Some(verified_olm()),
                notifies: false,
            },
        )
        .await;
        assert!(observed.failed);
        assert!(observed.log.stored.is_empty());
        assert!(observed.log.crypto_trust.is_empty());
        assert!(observed.log.attempts.is_empty());
        assert!(observed.frame.is_none());
    }
}
