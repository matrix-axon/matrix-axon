//! Per-account [`Client`] lifecycle: the single authority on whether a client
//! exists for an account and how it is built.
//!
//! [`ClientManager`] owns connection only — building the SQLite-backed
//! [`Client`], authenticating it (login on first boot, session restore
//! thereafter, via [`connect_account`]), and
//! caching one Arc-backed client per `account_id`. It runs no retry loop of its
//! own: the sync supervisor (see [`engine`](crate::engine)) is the always-on
//! caller that keeps each account online via its backoff loop, and the message
//! gateway ([`SdkGateway`](crate::gateway)) is an occasional lazy caller. Both go
//! through [`get_or_connect`](ClientManager::get_or_connect), whose per-account
//! single-flight guard ensures concurrent callers coalesce onto one connect
//! rather than building two clients.
//!
//! Message semantics (send/edit/redact/react) deliberately live in a separate
//! type so this one stays purely about connections (single responsibility).

use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_core::SyncConfig;
use axon_store::{Account, AccountState, Store};
use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk::{Client, Room};
use tokio::sync::{Mutex as AsyncMutex, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use crate::client::{
    adopt_matrix_oauth_acquire_staging, connect_account, finish_matrix_oauth_acquire_adoption,
    import_token_new_device, login_new_device, AccountClient,
};
use crate::error::{GatewayError, SyncError};
use crate::homeserver_gate::{HomeserverGate, HomeserverGates};
use crate::lifecycle::encryption_recovery::RecoveryFlow;
use crate::notification_settings::SharedNotificationSettings;
use crate::{InsecureDevicesError, LifecycleError};

/// A per-account connection slot. The slot's [`AsyncMutex`] is what makes a
/// connect single-flight: the first caller holds it across the (awaiting)
/// connect while later callers for the same account wait, then observe the
/// freshly cached client instead of starting their own connect. `None` means
/// "not connected yet"; `Some` caches the live client (clones are cheap — the
/// SDK client is Arc-backed).
type Slot = Arc<ClientSlot>;

#[derive(Default)]
struct ClientSlot {
    client: AsyncMutex<ClientState>,
    requests: Arc<RwLock<()>>,
}

/// Keeps request admission open for the full lifetime of the SDK handle,
/// including when a gateway resolves a room from the client.
pub(crate) struct ClientRequest<T> {
    inner: AccountClient<T>,
    generation: ClientGeneration,
    notifications: SharedNotificationSettings,
    _guard: OwnedRwLockReadGuard<()>,
}

/// Which installed client a [`ClientRequest`] came from. Every client the
/// manager puts in a slot gets the next one, so a rebuilt client is told
/// apart from the one it replaced even when it restores the same device, and
/// a later client always has the higher one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ClientGeneration(pub(crate) u64);

impl ClientGeneration {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl<T> ClientRequest<T> {
    /// The installed client this request uses.
    pub(crate) fn generation(&self) -> ClientGeneration {
        self.generation
    }

    /// The installed client's one push-rule view (ADR 0145), shared with its
    /// sync run.
    pub(crate) fn notifications(&self) -> &SharedNotificationSettings {
        &self.notifications
    }
}

impl<T> Deref for ClientRequest<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl ClientRequest<Client> {
    /// Keep the request lease throughout a recovery or manual sweep.
    pub(crate) fn account_client(&self) -> &AccountClient {
        &self.inner
    }

    pub(crate) fn room(self, room_id: &RoomId) -> Option<ClientRequest<Room>> {
        Some(ClientRequest {
            inner: self.inner.room(room_id)?,
            generation: self.generation,
            notifications: self.notifications,
            _guard: self._guard,
        })
    }
}

/// The SDK's client context survives every clone of the client, including SDK
/// tasks and handles reached through a Room. This token fires when the last
/// such owner is gone. It also covers aborted sync runs whose children did not
/// get to finish their usual cleanup.
#[derive(Clone)]
struct ClientLifetime {
    _signal: Arc<DropGuard>,
}

struct ManagedClient {
    client: AccountClient,
    generation: ClientGeneration,
    dropped: CancellationToken,
    pending_recovery: Option<RecoveryFlow>,
    /// Holds a clone of `client` once filled, so it must leave the slot with
    /// it: [`ClientState::take`] drops it, and the retired client can close.
    notifications: SharedNotificationSettings,
}

#[derive(Default)]
struct ClientState {
    live: Option<ManagedClient>,
    retired: Vec<CancellationToken>,
}

impl ClientState {
    fn put(&mut self, client: AccountClient) -> ClientGeneration {
        let dropped = CancellationToken::new();
        client.add_event_handler_context(ClientLifetime {
            _signal: Arc::new(dropped.clone().drop_guard()),
        });
        let generation = ClientGeneration::next();
        self.live = Some(ManagedClient {
            client,
            generation,
            dropped,
            pending_recovery: None,
            notifications: SharedNotificationSettings::default(),
        });
        generation
    }

    fn take(&mut self) -> Option<Client> {
        let ManagedClient {
            client, dropped, ..
        } = self.live.take()?;
        self.retired.retain(|token| !token.is_cancelled());
        self.retired.push(dropped);
        Some(client.into_sdk())
    }

    fn check_retired(&mut self) -> Result<(), SyncError> {
        self.retired.retain(|token| !token.is_cancelled());
        if self.retired.is_empty() {
            Ok(())
        } else {
            Err(SyncError::Sdk(
                "the previous Matrix client is still closing".to_owned(),
            ))
        }
    }
}

/// What [`ClientManager::connect`] hands out: the installed client and what
/// belongs to it.
struct Connected {
    client: AccountClient,
    generation: ClientGeneration,
    notifications: SharedNotificationSettings,
}

impl From<&ManagedClient> for Connected {
    fn from(managed: &ManagedClient) -> Self {
        Self {
            client: managed.client.clone(),
            generation: managed.generation,
            notifications: managed.notifications.clone(),
        }
    }
}

/// Rooms the homeserver has positively denied knowing (ADR 0094), keyed by the
/// account that asked. Shared between the gateway — which learns it from a
/// membership call's `404` — and the invite watcher, which must not re-persist
/// a `room_invites` row for one.
///
/// Keyed `account_id → rooms` rather than as a flat set of pairs: the invite
/// watcher asks "every dead room for *this* account" once per sweep tick, and
/// a flat set makes that a scan-and-clone over every account's entries
/// combined.
///
/// This exists only to shadow one live [`Client`]'s in-memory room list, which
/// keeps reporting a disowned room as `Invited` because matrix-sdk offers no
/// way to evict one. So its lifetime is the client's, not the process's:
/// [`evict`](ClientManager::evict) drops the account's entries along with the
/// client, and the durable half of the evidence — the gateway's
/// `StateStore::remove_room` — is what a rebuilt client reads instead. That
/// bounds the map by *live* accounts rather than by accumulated disowned rooms
/// over uptime.
///
/// If that state-store removal had failed, a rebuilt client resurrects the
/// room and the row returns. That is the direction ADR 0091 chose: a stale row
/// is visible and the user can clear it; a wrongly-deleted one is silent.
type DeadRooms = Arc<Mutex<HashMap<Uuid, HashSet<OwnedRoomId>>>>;

/// Owns and caches one matrix-rust-sdk [`Client`] per account. Cheap to
/// [`Clone`] — every field is a handle — so it is shared by both the sync
/// supervisor and the message gateway.
#[derive(Clone)]
pub struct ClientManager {
    store: Store,
    config: SyncConfig,
    /// `account_id → slot`. The outer (std) mutex is held only briefly to fetch
    /// or insert a slot; the awaiting connect happens under the slot's own async
    /// mutex, so connects for different accounts never block each other and a
    /// connect never blocks the map.
    slots: Arc<Mutex<HashMap<Uuid, Slot>>>,
    /// Accounts whose adopted Matrix OAuth store opened successfully but whose
    /// displaced-store cleanup failed. Cached-client calls retry only these
    /// entries; a cold connect always checks once so restart recovery does not
    /// depend on this process-local set.
    pending_adoption_cleanup: Arc<Mutex<HashSet<Uuid>>>,
    /// Rooms the homeserver says it does not know. See [`DeadRooms`].
    dead_rooms: DeadRooms,
    /// One load gate per homeserver, shared by every account using it (ADR 0122).
    gates: HomeserverGates,
    /// Each running account's room-detail acquisition queue (ADR 0126).
    acquisitions: crate::acquisition::RoomDetailAcquisitions,
    room_identity_changes: crate::room_identity::RoomIdentityChanges,
    /// Sessions the homeserver ended, from the supervisor to the sign-out task
    /// (ADR 0154).
    session_rejections: crate::session_rejection::SessionRejections,
    /// Each account's homeserver upload limit (ADR 0143 section 6).
    upload_limits: crate::upload_limits::HomeserverUploadLimitCache,
}

impl ClientManager {
    /// Build a manager over the store handle and sync config. No clients are
    /// connected until [`get_or_connect`](Self::get_or_connect) is first called
    /// for an account.
    pub fn new(store: Store, config: SyncConfig) -> Self {
        Self {
            store,
            config,
            slots: Arc::new(Mutex::new(HashMap::new())),
            pending_adoption_cleanup: Arc::new(Mutex::new(HashSet::new())),
            dead_rooms: Arc::new(Mutex::new(HashMap::new())),
            gates: HomeserverGates::default(),
            acquisitions: Default::default(),
            room_identity_changes: Default::default(),
            session_rejections: Default::default(),
            upload_limits: Default::default(),
        }
    }

    /// Whether leaving a room also deletes its stored history (ADR 0044).
    pub(crate) fn purge_on_leave(&self) -> bool {
        self.config.purge_on_leave
    }

    /// The load gate for the homeserver `client` uses (ADR 0122).
    pub(crate) fn homeserver_gate(&self, client: &Client) -> Arc<HomeserverGate> {
        self.gates.for_client(client)
    }

    /// Every homeserver's load gate, for `GET /v1/status`.
    pub(crate) fn homeserver_gates(&self) -> HomeserverGates {
        self.gates.clone()
    }

    /// Each running account's room-detail acquisition queue (ADR 0126).
    pub(crate) fn room_detail_acquisitions(&self) -> crate::acquisition::RoomDetailAcquisitions {
        self.acquisitions.clone()
    }

    /// Each account's homeserver upload limit (ADR 0143 section 6).
    pub(crate) fn upload_limit_cache(&self) -> crate::upload_limits::HomeserverUploadLimitCache {
        self.upload_limits.clone()
    }

    pub(crate) fn room_identity_changes(&self) -> crate::room_identity::RoomIdentityChanges {
        self.room_identity_changes.clone()
    }

    /// Where the supervisor reports a session the homeserver ended (ADR 0154).
    pub(crate) fn session_rejections(&self) -> crate::session_rejection::SessionRejections {
        self.session_rejections.clone()
    }

    async fn finish_adoption_cleanup(&self, account_id: Uuid) {
        match finish_matrix_oauth_acquire_adoption(&self.config, account_id).await {
            Ok(()) => {
                self.pending_adoption_cleanup
                    .lock()
                    .expect("pending Matrix OAuth adoption cleanup set poisoned")
                    .remove(&account_id);
            }
            Err(error) => {
                self.pending_adoption_cleanup
                    .lock()
                    .expect("pending Matrix OAuth adoption cleanup set poisoned")
                    .insert(account_id);
                tracing::warn!(
                    %account_id,
                    error = %error,
                    "failed to remove previous Matrix OAuth SDK store; will retry"
                );
            }
        }
    }

    async fn retry_pending_adoption_cleanup(&self, account_id: Uuid) {
        let pending = self
            .pending_adoption_cleanup
            .lock()
            .expect("pending Matrix OAuth adoption cleanup set poisoned")
            .contains(&account_id);
        if pending {
            self.finish_adoption_cleanup(account_id).await;
        }
    }

    /// Record that the homeserver denied knowing `room_id` for this account
    /// (ADR 0094). Called by the gateway when a membership verb comes back
    /// `404 M_NOT_FOUND`/`M_UNKNOWN`.
    pub(crate) fn mark_room_dead(&self, account_id: Uuid, room_id: OwnedRoomId) {
        self.dead_rooms
            .lock()
            .expect("dead room set poisoned")
            .entry(account_id)
            .or_default()
            .insert(room_id);
    }

    /// Whether the homeserver has denied knowing this room for this account.
    /// The invite watcher consults this before persisting a `room_invites`
    /// row, because the SDK's in-memory room list still carries the room until
    /// the process restarts (ADR 0094).
    pub(crate) fn is_room_dead(&self, account_id: Uuid, room_id: &RoomId) -> bool {
        self.dead_rooms
            .lock()
            .expect("dead room set poisoned")
            .get(&account_id)
            .is_some_and(|rooms| rooms.contains(room_id))
    }

    /// Every room this account's homeserver has disowned, for the invite
    /// watcher's sweep.
    ///
    /// Reads the set; it is not drained. A dead room must keep suppressing the
    /// `room_invites` row for as long as this client's in-memory list still
    /// reports it as invited, which is until the client is evicted or the
    /// process restarts.
    pub(crate) fn dead_rooms_for(&self, account_id: Uuid) -> Vec<OwnedRoomId> {
        self.dead_rooms
            .lock()
            .expect("dead room set poisoned")
            .get(&account_id)
            .map(|rooms| rooms.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Fetch (or create) the connection slot for `account_id`.
    fn slot(&self, account_id: Uuid) -> Slot {
        let mut map = self.slots.lock().expect("client slot map poisoned");
        map.entry(account_id).or_default().clone()
    }

    /// Peek the cached client for `account_id` without connecting and without
    /// waiting on an in-flight connect. Used by the GET/list backup snapshot
    /// (ADR 0098): a cold connect or a hung slot lock must not pin account
    /// reads. `None` if nothing is cached or the slot is currently locked.
    pub(crate) fn cached(&self, account_id: Uuid) -> Option<ClientRequest<Client>> {
        let slot = self.slot(account_id);
        let request = slot.requests.clone().try_read_owned().ok()?;
        let state = slot.client.try_lock().ok()?;
        let managed = state.live.as_ref()?;
        Some(ClientRequest {
            inner: managed.client.clone(),
            generation: managed.generation,
            notifications: managed.notifications.clone(),
            _guard: request,
        })
    }

    /// Borrow a client for an ordinary request, connecting on demand. The
    /// account's replacement cannot pass the write barrier until it drops.
    pub(crate) async fn get_or_connect(
        &self,
        account_id: Uuid,
    ) -> Result<ClientRequest<Client>, GatewayError> {
        let slot = self.slot(account_id);
        let request = slot.requests.clone().read_owned().await;
        let Connected {
            client,
            generation,
            notifications,
        } = self.connect(account_id).await?;
        Ok(ClientRequest {
            inner: client,
            generation,
            notifications,
            _guard: request,
        })
    }

    /// Connect for the supervised run or an operation holding the identity
    /// lock. Those owners either drop their handles before retiring the client
    /// or register cancellable verification drivers. Ordinary callers must use
    /// the leased entry point.
    pub(crate) async fn get_or_connect_unleased(
        &self,
        account_id: Uuid,
    ) -> Result<Client, GatewayError> {
        Ok(self.connect(account_id).await?.client.into_sdk())
    }

    /// [`get_or_connect_unleased`](Self::get_or_connect_unleased) for the
    /// supervised run, which needs the installed client's crypto store (ADR
    /// 0147) and push-rule view (ADR 0145) from the same generation.
    pub(crate) async fn get_or_connect_for_run(
        &self,
        account_id: Uuid,
    ) -> Result<(AccountClient, SharedNotificationSettings), GatewayError> {
        let Connected {
            client,
            notifications,
            ..
        } = self.connect(account_id).await?;
        Ok((client, notifications))
    }

    /// The cached client, or a new one, and which installed client it is.
    async fn connect(&self, account_id: Uuid) -> Result<Connected, GatewayError> {
        let slot = self.slot(account_id);
        let mut guard = slot.client.lock().await;
        if let Some(managed) = guard.live.as_ref() {
            let connected = Connected::from(managed);
            drop(guard);
            self.retry_pending_adoption_cleanup(account_id).await;
            return Ok(connected);
        }
        let account = self
            .store
            .get_account(account_id)
            .await
            .map_err(|e| GatewayError::NotConnected(e.to_string()))?
            .ok_or(GatewayError::UnknownAccount(account_id))?;

        // Only `active` accounts get a *new* client. The supervisor lists only
        // active rows, but the gateway connects lazily for any id an API send
        // names, so the cold-connect gate lives here too. Note this runs only on a
        // cache miss: an account that already has a cached client (above) is not
        // re-checked, so this gate alone doesn't sever a *connected* account on a
        // state change. The lifecycle verbs do that actively — logout/delete flip
        // the row out of `active` *first* (so this gate refuses any new connect),
        // then stop the account's supervised task and take its cached client out
        // of the slot (see `take`) (ADR 0022).
        if account.state != AccountState::Active {
            return Err(GatewayError::AccountNotActive(account_id));
        }

        guard.check_retired()?;
        let client = connect_account(&self.store, &account, &self.config).await?;
        self.finish_adoption_cleanup(account_id).await;
        guard.put(client);
        let managed = guard.live.as_ref().expect("a client was just put");
        Ok(Connected::from(managed))
    }

    /// Log `account` in as a fresh device and cache the resulting live client in
    /// its connection slot, so the supervised sync task's first
    /// [`get_or_connect`](Self::get_or_connect) reuses this client rather than
    /// building a second one (ADR 0021). The lifecycle layer calls this under its
    /// per-identity lock, having already resolved/minted the row; the caller flips
    /// the row to `active` and spawns the task only on success.
    ///
    /// Holding the slot lock across the login makes it single-flight with any
    /// concurrent `get_or_connect`. Any previously cached client is discarded
    /// first (a reactivated row may carry a stale slot from a prior session).
    pub async fn login(&self, account: &Account, password: &str) -> Result<Client, SyncError> {
        let slot = self.slot(account.account_id);
        let mut guard = slot.client.lock().await;
        drop(guard.take());
        guard.check_retired()?;
        let client = login_new_device(&self.store, account, &self.config, password).await?;
        guard.put(client.clone());
        Ok(client.into_sdk())
    }

    /// Adopt an existing `access_token` + `device_id` as a fresh device session
    /// for `account` and cache the resulting live client, exactly like
    /// [`login`](Self::login) but for a pre-existing token instead of a
    /// password. Same single-flight/cache-discard semantics.
    pub async fn import_token(
        &self,
        account: &Account,
        access_token: &str,
        device_id: &str,
    ) -> Result<Client, SyncError> {
        let slot = self.slot(account.account_id);
        let mut guard = slot.client.lock().await;
        drop(guard.take());
        guard.check_retired()?;
        let client =
            import_token_new_device(&self.store, account, &self.config, access_token, device_id)
                .await?;
        guard.put(client.clone());
        Ok(client.into_sdk())
    }

    /// Promote an authenticated Matrix OAuth QR-login client from its staging
    /// store into `account`'s permanent connection slot.
    ///
    /// The acquisition client is built with SQLite paths under
    /// `.matrix-oauth-acquire`; renaming that directory does not rewrite the
    /// paths held by its connection pools. Drop it before the rename, then build
    /// and restore a fresh client from the durable session at the permanent
    /// account path. Holding the slot lock across the whole handoff keeps this
    /// single-flight with every lazy connection attempt. The row remains
    /// `deactivated` until the lifecycle finalizer activates it afterward.
    ///
    /// A failed first restore after a successful adoption is not a promotion
    /// failure. The lifecycle finalizer can still activate and supervise the
    /// durable account, and the ordinary supervisor will retry the cold connect
    /// with backoff. The displaced store remains available until one of those
    /// attempts opens the adopted store and completes its retryable cleanup.
    pub(crate) async fn promote_matrix_oauth_acquire(
        &self,
        account: &Account,
        staging_dir_name: &str,
        acquisition_client: Client,
    ) -> Result<(), SyncError> {
        let slot = self.slot(account.account_id);
        let mut guard = slot.client.lock().await;
        drop(guard.take());
        guard.check_retired()?;
        drop(acquisition_client);

        adopt_matrix_oauth_acquire_staging(&self.config, staging_dir_name, account.account_id)
            .await?;
        match connect_account(&self.store, account, &self.config).await {
            Ok(permanent_client) => {
                self.finish_adoption_cleanup(account.account_id).await;
                guard.put(permanent_client);
            }
            Err(error) => {
                self.pending_adoption_cleanup
                    .lock()
                    .expect("pending Matrix OAuth adoption cleanup set poisoned")
                    .insert(account.account_id);
                tracing::warn!(
                    account_id = %account.account_id,
                    user_id = %account.user_id,
                    error = %error,
                    "adopted Matrix OAuth SDK store but initial restore failed; supervisor will retry"
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn lock_client_requests(&self, account_id: Uuid) -> OwnedRwLockWriteGuard<()> {
        self.slot(account_id).requests.clone().write_owned().await
    }

    /// The lifecycle has drained requests and stopped sync. Retire the old
    /// client and wait for any remaining SDK handles before committing the
    /// policy. On timeout the old setting survives and cold connects continue
    /// to refuse the slot until retirement completes.
    pub(crate) async fn set_exclude_insecure_devices(
        &self,
        account_id: Uuid,
        enabled: bool,
        drain_timeout: Duration,
    ) -> Result<(), InsecureDevicesError> {
        let slot = self.slot(account_id);
        let mut state = slot.client.lock().await;
        drop(state.take());
        self.clear_dead_rooms(account_id);
        let retired =
            futures_util::future::join_all(state.retired.iter().map(CancellationToken::cancelled));
        tokio::time::timeout(drain_timeout, retired)
            .await
            .map_err(|_| InsecureDevicesError::ClientRetiring)?;
        state.retired.clear();
        self.store
            .set_exclude_insecure_devices(account_id, enabled)
            .await
            .map_err(LifecycleError::from)?;
        Ok(())
    }

    /// Access a pending recovery step only while the same client is installed.
    /// Taking or evicting the slot drops the step and its SDK handle together.
    pub(crate) async fn with_pending_recovery<T>(
        &self,
        account_id: Uuid,
        generation: ClientGeneration,
        f: impl FnOnce(&mut Option<RecoveryFlow>) -> T,
    ) -> Option<T> {
        let slot = self.slot(account_id);
        let mut state = slot.client.lock().await;
        let managed = state
            .live
            .as_mut()
            .filter(|client| client.generation == generation)?;
        Some(f(&mut managed.pending_recovery))
    }

    /// Take the cached client for `account_id` out of its slot, returning it (or
    /// `None` if nothing is cached). This both *yields* the client — so the caller
    /// can do one last thing with it, e.g. invalidate the device token upstream on
    /// logout — and *evicts* it (the slot is left empty), atomically under the slot
    /// lock so a concurrent [`get_or_connect`](Self::get_or_connect) can't observe a
    /// half-removed client. Unlike [`evict`](Self::evict), which drops the client,
    /// this one returns it.
    pub async fn take(&self, account_id: Uuid) -> Option<Client> {
        let slot = self.slot(account_id);
        let mut guard = slot.client.lock().await;
        let client = guard.take();
        // Only tidies the map: a rebuilt client has a new generation, so it
        // never inherits this entry either way.
        self.upload_limits.forget(account_id);
        client
    }

    /// Put a client straight into an account's slot, standing in for a connect.
    /// Lets a test exercise the cached-client paths (eviction on logout, the
    /// cache-hit fast path) without a reachable homeserver.
    #[cfg(test)]
    pub(crate) async fn inject_for_test(&self, account_id: Uuid, client: Client) {
        self.inject_account_for_test(account_id, AccountClient::sdk_only(client))
            .await;
    }

    #[cfg(test)]
    pub(crate) async fn inject_account_for_test(&self, account_id: Uuid, client: AccountClient) {
        self.slot(account_id).client.lock().await.put(client);
    }

    /// Drop the cached client for `account_id` so the next
    /// [`get_or_connect`](Self::get_or_connect) rebuilds it. Called by the sync
    /// supervisor when a run fails, so a supervised restart reconnects cleanly.
    /// A no-op if nothing is cached.
    ///
    /// Awaits the slot lock rather than skipping when it's held (unlike a
    /// `try_lock`, which would let a concurrent `get_or_connect`'s cache-hit read
    /// win the race and leave the stale, about-to-be-replaced client cached —
    /// the next supervised run would then reuse it and pile a second set of
    /// event handlers onto it; see issue #289).
    ///
    /// Also drops the account's [`DeadRooms`] entries. They only ever existed
    /// to shadow the evicted client's stale in-memory room list; the rebuilt
    /// client reads the SDK state store the gateway already removed the room
    /// from, so re-deriving from scratch is both correct and what keeps the
    /// map bounded by live accounts instead of by process uptime.
    pub async fn evict(&self, account_id: Uuid) {
        let slot = {
            let map = self.slots.lock().expect("client slot map poisoned");
            map.get(&account_id).cloned()
        };
        if let Some(slot) = slot {
            drop(slot.client.lock().await.take());
        }
        self.clear_dead_rooms(account_id);
    }

    fn clear_dead_rooms(&self, account_id: Uuid) {
        self.dead_rooms
            .lock()
            .expect("dead room set poisoned")
            .remove(&account_id);
    }

    /// Expose an account's raw connection slot, so a test can hold its lock
    /// itself to simulate a concurrent `get_or_connect`/`login` in flight.
    #[cfg(test)]
    fn slot_for_test(&self, account_id: Uuid) -> Slot {
        self.slot(account_id)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Build a manager over the test DB. `evict`/`inject_for_test` never touch
    /// the store, so no account row is needed — only a live `Store` to satisfy
    /// `ClientManager::new`.
    async fn manager() -> ClientManager {
        let url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for integration tests");
        let store = Store::connect(&url, 5).await.expect("connect + migrate");
        let config = SyncConfig {
            data_dir: std::env::temp_dir().join("axon-manager-test"),
            store_key: Some("test-key".to_owned()),
            timeline_limit: 1,
            live_event_buffer: 16,
            ..SyncConfig::default()
        };
        ClientManager::new(store, config)
    }

    /// `server_versions` skips the discovery request, so this builds offline.
    async fn offline_client() -> Client {
        Client::builder()
            .homeserver_url("http://127.0.0.1:9") // nothing listens; requests fail fast
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .build()
            .await
            .expect("offline client")
    }

    #[tokio::test]
    async fn a_retired_slot_refuses_reconnect_until_raw_sdk_clones_are_gone() {
        let mut state = ClientState::default();
        let clone = offline_client().await;
        state.put(AccountClient::sdk_only(clone.clone()));
        drop(state.take());
        assert!(state.check_retired().is_err());
        drop(clone);
        assert!(state.check_retired().is_ok());
    }

    #[tokio::test]
    async fn an_installed_account_handle_pins_its_store_through_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let passphrase = Uuid::new_v4().to_string();
        let config = crate::client::sqlite_config(dir.path(), &passphrase);
        let builder = Client::builder()
            .homeserver_url("http://127.0.0.1:9")
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11]);
        let client =
            crate::client::build_account_client(builder, &config, crate::megolm_replay::deny_all())
                .await
                .unwrap();
        let store = Arc::downgrade(client.crypto_store_for_test());
        let mut state = ClientState::default();
        state.put(client);

        let connected = Connected::from(state.live.as_ref().unwrap());
        assert!(store.ptr_eq(&Arc::downgrade(connected.client.crypto_store_for_test())));

        drop(state.take());
        assert!(state.check_retired().is_err());
        drop(connected);
        assert!(state.check_retired().is_ok());
        assert!(store.upgrade().is_none());
    }

    /// Regression for issue #289: the old `evict` used `try_lock` and silently
    /// skipped when the slot was held by a concurrent `get_or_connect`, leaving
    /// the stale client cached for the next supervised restart to reuse (and
    /// pile a second set of event handlers onto). `evict` must instead await
    /// the lock and still clear the slot once the holder releases it.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn evict_awaits_a_held_slot_lock_instead_of_skipping() {
        let manager = manager().await;
        let account_id = Uuid::new_v4();
        manager
            .inject_for_test(account_id, offline_client().await)
            .await;

        // Simulate a concurrent `get_or_connect` holding the slot lock.
        let slot = manager.slot_for_test(account_id);
        let guard = slot.client.lock().await;

        let evicting_manager = manager.clone();
        let evict = tokio::spawn(async move {
            evicting_manager.evict(account_id).await;
        });

        // Give `evict` a chance to run; a `try_lock`-based implementation would
        // already have returned by now instead of blocking on the held lock.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !evict.is_finished(),
            "evict must block while the slot lock is held, not skip"
        );

        drop(guard);
        evict.await.expect("evict task panicked");

        assert!(
            manager.take(account_id).await.is_none(),
            "evict must clear the slot once the lock is released"
        );
    }

    /// The dead-room set (ADR 0094) is per-account and per-client: one
    /// account's disowned room must not be visible to another, and evicting a
    /// client must take its shadow of that client's in-memory room list with
    /// it. Without the purge in `evict` the map would grow with account churn
    /// for the life of the process.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn dead_rooms_are_scoped_to_one_account_and_die_with_its_client() {
        let manager = manager().await;
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let disowned = RoomId::parse("!disowned:example.org").expect("valid room id");
        let live = RoomId::parse("!live:example.org").expect("valid room id");

        manager.inject_for_test(first, offline_client().await).await;
        manager.mark_room_dead(first, disowned.to_owned());

        assert!(manager.is_room_dead(first, &disowned));
        assert!(
            !manager.is_room_dead(first, &live),
            "only the room the homeserver disowned is dead"
        );
        assert!(
            !manager.is_room_dead(second, &disowned),
            "one account's 404 says nothing about another account's room"
        );
        assert_eq!(manager.dead_rooms_for(first), vec![disowned.to_owned()]);
        assert!(manager.dead_rooms_for(second).is_empty());

        // Reading the set must not drain it: the SDK keeps reporting the room
        // as invited until the client goes away, so every sweep tick needs the
        // same answer.
        assert_eq!(manager.dead_rooms_for(first), vec![disowned.to_owned()]);

        manager.evict(first).await;
        assert!(
            !manager.is_room_dead(first, &disowned),
            "evict must drop the shadow along with the client it shadowed"
        );
        assert!(manager.dead_rooms_for(first).is_empty());
    }
}
