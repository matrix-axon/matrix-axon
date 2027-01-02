//! Shared router state.
//!
//! Handlers extract the pieces they need via [`FromRef`] rather than the whole
//! [`AppState`], so adding a field is a one-line change here plus the new
//! extractor — existing handlers that pull `State<Store>` are untouched. The
//! live-event sender is exactly that: the `/v1/ws` handler pulls
//! `State<broadcast::Sender<LiveFrame>>`, the read handlers are unchanged.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axon_core::{BasePath, LiveFrame, PushMaterial};
use axon_store::Store;
use axum::extract::FromRef;
use tokio::sync::{broadcast, Notify};

use crate::auth::TokenVerifier;
use crate::backfill::{BackfillStatusProvider, NoBackfillStatus};
use crate::backup_state::{BackupStateProvider, NoBackupState};
use crate::build_info::BuildInfo;
use crate::devices::DeviceListService;
use crate::homeserver_status::{HomeserverStatusProvider, NoHomeserverStatus};
use crate::lifecycle::AccountLifecycle;
use crate::matrix_oauth_acquire::{MatrixOAuthQrAcquireService, NoopMatrixOAuthQrAcquire};
use crate::matrix_oauth_browser::{MatrixOAuthBrowserService, NoopMatrixOAuthBrowser};
use crate::matrix_oauth_grant::{MatrixOAuthQrGrantService, NoopMatrixOAuthQrGrant};
use crate::media::MediaProxy;
use crate::member_profiles::{MemberProfileService, NoopMemberProfileService};
use crate::oauth::OAuthRuntime;
use crate::room_identity::RoomIdentityService;
use crate::search::SearchQuery;
use crate::sender::{
    AccountActionsSender, EphemeralSender, ImagePackSender, LeaveOutcome, MembershipSender,
    MessageSender, NotificationSettingsSender, PowerLevelsSender, RoomEntrySender,
    RoomSettingsSender, SendError,
};
use crate::sync_state::{NoSyncState, SyncStateProvider};
use crate::sync_status::{NoSyncStatus, SyncStatusProvider};
use crate::trust::SenderTrustService;
use crate::upload_limit::{NoUploadLimit, UploadLimitProvider};
use crate::uploads::{
    StageUploadError, StageUploadRequest, StagedUpload, StagedUploadService, UploadStream,
};
use crate::verification::VerificationService;

/// How often an established `/v1/ws` socket re-checks its bearer token. Token
/// revocation happens out-of-process (the `axon token revoke` CLI writes the DB,
/// the running server never gets an in-process signal), so a live socket has to
/// poll to notice it; this bounds how long a revoked client keeps receiving
/// frames. Tests shorten it via [`AppState::with_ws_revalidation_interval`].
const DEFAULT_WS_REVALIDATION_INTERVAL: Duration = Duration::from_secs(30);

/// How often an established `/v1/ws` socket emits a `heartbeat` frame.
///
/// A live tail is silent whenever nothing is happening, so a client cannot tell
/// an idle account from a connection that has stopped carrying bytes. That
/// distinction matters most on a phone: a WiFi→cell handover leaves the socket
/// bound to an interface with no route, and because neither peer sends a FIN or
/// an RST it stays `OPEN` on both sides indefinitely. A periodic beat makes the
/// silence measurable, so a client that watches for it can replace a socket
/// that has gone quiet. Nothing consumes it in this repository yet: the web
/// client's silence watchdog is PR #421 and the TUI's is tracked in #418, both
/// separate under the one-silo rule. Until one lands this frame is emitted and
/// ignored, which is intended and harmless — every client drops unknown tags
/// by construction.
///
/// This is deliberately *not* a protocol-level WebSocket ping. A browser
/// answers those inside its networking stack and exposes nothing to JavaScript,
/// so a ping tells the server its peer is alive but tells the page nothing at
/// all. The beat rides the ordinary frame channel because that is the only
/// channel a browser client can observe. Tests shorten it via
/// [`AppState::with_ws_heartbeat_interval`].
const DEFAULT_WS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// Everything the HTTP/WebSocket handlers share. Cheap to [`Clone`] (its fields
/// are all handles).
#[derive(Clone)]
pub struct AppState {
    /// Explicit homeserver preview generation; defaults to unsupported.
    pub preview_generator: Arc<dyn crate::PreviewGenerator>,
    /// Database handle.
    pub store: Store,
    /// Producer end of the live-event bus, owned by the sync engine. The
    /// `/v1/ws` handler calls [`broadcast::Sender::subscribe`] on a clone of
    /// this once per connection.
    pub live: broadcast::Sender<LiveFrame>,
    /// Outbound-message port for the mutation handlers. The concrete
    /// implementation (the sync engine's SDK gateway) is injected by the binary
    /// via an adapter, so this crate stays free of `axon-sync`/`matrix-sdk`.
    pub sender: Arc<dyn MessageSender>,
    /// Outbound-ephemeral port for the read-receipt and typing-notice routes
    /// (ADR 0067 / ADR 0068 M19a). Defaults to a no-op so tests and
    /// non-sync configurations that don't inject one keep compiling; the
    /// binary overrides it via [`with_ephemeral`](Self::with_ephemeral).
    pub ephemeral: Arc<dyn EphemeralSender>,
    /// Room-membership port for the leave/forget/invite/kick/ban/unban routes
    /// (ADR 0068 M19b). Defaults to a no-op so tests and non-sync
    /// configurations that don't inject one keep compiling; the binary
    /// overrides it via [`with_membership`](Self::with_membership).
    pub membership: Arc<dyn MembershipSender>,
    /// Room-entry port for the join/knock/create_room/create_dm routes
    /// (ADR 0068 M19c). Defaults to a no-op so tests and non-sync
    /// configurations that don't inject one keep compiling; the binary
    /// overrides it via [`with_room_entry`](Self::with_room_entry).
    pub room_entry: Arc<dyn RoomEntrySender>,
    /// Room-settings port for the name/topic/avatar/tags routes (ADR 0068
    /// M19d). Defaults to a no-op so tests and non-sync configurations that
    /// don't inject one keep compiling; the binary overrides it via
    /// [`with_room_settings`](Self::with_room_settings).
    pub room_settings: Arc<dyn RoomSettingsSender>,
    /// Outbound image-pack port (ADR 0156). Defaults to a no-op that reports
    /// [`SendError::Unavailable`], overridden by the binary via
    /// [`with_image_packs`](Self::with_image_packs).
    pub image_packs: Arc<dyn ImagePackSender>,
    /// Power-levels port for the `PUT`/`GET .../power_levels` routes (ADR
    /// 0068 M19e). Defaults to a no-op so tests and non-sync configurations
    /// that don't inject one keep compiling; the binary overrides it via
    /// [`with_power_levels`](Self::with_power_levels).
    pub power_levels: Arc<dyn PowerLevelsSender>,
    /// Notification-settings port for the room-mode and account-default
    /// routes (ADR 0145 § 1). Defaults to a no-op so tests and non-sync
    /// configurations that don't inject one keep compiling; the binary
    /// overrides it via
    /// [`with_notification_settings`](Self::with_notification_settings).
    pub notification_settings: Arc<dyn NotificationSettingsSender>,
    /// Account-actions port for the profile/ignore-list/directory-search
    /// routes (ADR 0068 M19f). Defaults to a no-op so tests and non-sync
    /// configurations that don't inject one keep compiling; the binary
    /// overrides it via [`with_account_actions`](Self::with_account_actions).
    pub account_actions: Arc<dyn AccountActionsSender>,
    /// Account-lifecycle port for the login handler (and later logout/delete).
    /// Injected by the binary via an adapter over the sync engine, same as
    /// `sender`.
    pub lifecycle: Arc<dyn AccountLifecycle>,
    /// Pre-account Matrix OAuth QR-login flow driver (ADR 0097).
    pub matrix_oauth_acquire: Arc<dyn MatrixOAuthQrAcquireService>,
    /// Pre-account Matrix OAuth browser sign-in flow driver (ADR 0117).
    pub matrix_oauth_browser: Arc<dyn MatrixOAuthBrowserService>,
    /// Account-scoped Matrix OAuth QR login-grant driver (ADR 0097).
    pub matrix_oauth_grant: Arc<dyn MatrixOAuthQrGrantService>,
    /// Device-verification port for the `/v1/accounts/{id}/verify` handlers.
    /// Injected by the binary via an adapter over the sync engine, same as
    /// `lifecycle`.
    pub verify: Arc<dyn VerificationService>,
    /// Sender-trust port for the per-event verification-bundle handler (M7c).
    /// Injected by the binary via an adapter over the sync engine, same as
    /// `verify`.
    pub trust: Arc<dyn SenderTrustService>,
    /// Current room-member identity warnings and acknowledgement actions.
    pub room_identity: Option<Arc<dyn RoomIdentityService>>,
    /// Linked-event port for Matrix-link cards (ADR 0138 section 3): reads an
    /// event the store does not have from the account's homeserver. Defaults
    /// to one that never asks, so only stored events have cards; the binary
    /// injects an adapter over the sync engine via
    /// [`with_linked_events`](Self::with_linked_events).
    pub linked_events: Arc<dyn crate::linked_events::LinkedEventSource>,
    /// The media fields of events the linked-event route read from the
    /// homeserver, for the media routes' `room_id`/`event_id` scope (ADR 0138
    /// section 4).
    pub kept_media: Arc<crate::linked_events::KeptMedia>,
    /// Live media stream tickets (ADR 0139 section 5). In memory: a restart
    /// forgets them, and the client asks for a new one.
    pub stream_tickets: Arc<crate::stream_tickets::StreamTickets>,
    /// Device-list port for the `GET /v1/accounts/{id}/devices` handler (M16,
    /// ADR 0060). Injected by the binary via an adapter over the sync engine,
    /// same as `trust`.
    pub devices: Arc<dyn DeviceListService>,
    /// Bearer-token verifier (M7b): the seam the `/v1/` auth gate (the
    /// `require_bearer` middleware and the WebSocket upgrade) checks every
    /// request against. The shipped implementation is
    /// [`StoreTokenVerifier`](crate::auth::StoreTokenVerifier); a future OAuth
    /// issuer slots in here without touching any route.
    pub verifier: Arc<dyn TokenVerifier>,
    /// How often a live `/v1/ws` socket revalidates its token (see
    /// [`DEFAULT_WS_REVALIDATION_INTERVAL`]).
    ws_revalidation_interval: Duration,
    /// How often a live `/v1/ws` socket emits a liveness beat (see
    /// [`DEFAULT_WS_HEARTBEAT_INTERVAL`]).
    ws_heartbeat_interval: Duration,
    /// Media-proxy port for the `GET /v1/media/{account_id}/…` handler. The
    /// concrete implementation fetches via the SDK client's authenticated
    /// connection and is injected by the binary via an adapter.
    pub media: Arc<dyn MediaProxy>,
    /// Cached room-member profile port for best-effort avatar enrichment on
    /// `GET /v1/accounts/{id}/rooms/{room_id}/members`. Defaults to a no-op so
    /// tests and non-sync configurations keep returning store-backed rows.
    pub member_profiles: Arc<dyn MemberProfileService>,
    /// Staged-upload port for `POST`/`DELETE /v1/accounts/{id}/media/uploads`.
    /// The concrete implementation streams bytes to durable local storage and
    /// records metadata in Postgres.
    pub uploads: Arc<dyn StagedUploadService>,
    /// Image inspection for outbound staged media.
    send_thumbnailer: Option<Arc<dyn crate::SendThumbnailer>>,
    /// Asynchronous media sends (ADR 0143). `None` until the binary starts
    /// them with [`with_media_sends`](Self::with_media_sends): the routes then
    /// answer `503`, and `GET /v1/capabilities` does not advertise them.
    media_sends: Option<Arc<crate::MediaSends>>,
    /// Full-text-search port for `GET /v1/search` (M9b). `None` when search is
    /// disabled (`search.enabled = false`), in which case the handler returns
    /// `503`. The concrete implementation is an adapter over the `axon-search`
    /// Tantivy index, injected by the binary like the other ports.
    pub search: Option<Arc<dyn SearchQuery>>,
    /// Backfill status port for `GET /v1/status` (M10). Defaults to a no-op
    /// (always-healthy) provider; the binary injects an adapter over the sync
    /// engine's `BackfillHealth` via [`with_backfill_status`](Self::with_backfill_status).
    pub backfill_status: Arc<dyn BackfillStatusProvider>,
    /// Build identity for `GET /v1/status` (M10). Defaults to empty strings;
    /// the binary injects the real values via
    /// [`with_build_info`](Self::with_build_info).
    pub build_info: BuildInfo,
    /// Sync-service status port for `GET /v1/status` (M10-adjacent). Defaults to
    /// a no-op (no accounts) provider; the binary injects an adapter over the
    /// sync engine's `SyncHealth` via [`with_sync_status`](Self::with_sync_status).
    pub sync_status: Arc<dyn SyncStatusProvider>,
    /// Homeserver load-gate status port for `GET /v1/status` (ADR 0122).
    /// Defaults to a no-op (no homeservers) provider; the binary injects an
    /// adapter over the sync engine's `HomeserverGates` via
    /// [`with_homeserver_status`](Self::with_homeserver_status).
    pub homeserver_status: Arc<dyn HomeserverStatusProvider>,
    /// Room-detail acquisition port (ADR 0126) for `GET …/metadata` and `GET
    /// …/homeserver_details`. Defaults to acquiring nothing; the binary
    /// injects an adapter over the sync engine's acquisition workers via
    /// [`with_room_detail_acquisition`](Self::with_room_detail_acquisition).
    pub room_details: Arc<dyn crate::room_details::RoomDetailAcquirer>,
    /// Account sync-readiness port (ADR 0030, issue #241) for
    /// `AccountDto.sync_state` and the `account.sync_state` WS frame. Defaults
    /// to a no-op provider reporting `"connecting"` for every account; the
    /// binary injects an adapter over the sync engine's `SyncHealth` via
    /// [`with_sync_state`](Self::with_sync_state).
    pub sync_state: Arc<dyn SyncStateProvider>,
    /// Live megolm-backup snapshot port (ADR 0098) for `AccountDto.backup`.
    /// Defaults to the unknown snapshot (no homeserver call); the binary
    /// injects an adapter over the sync engine via
    /// [`with_backup_state`](Self::with_backup_state).
    pub backup_state: Arc<dyn BackupStateProvider>,
    /// Effective media upload limit port (ADR 0143 section 6) for
    /// `AccountDto.media_upload_limit`. Defaults to advertising none; the
    /// binary injects an adapter over the sync engine's cached homeserver
    /// limit via [`with_upload_limits`](Self::with_upload_limits).
    pub upload_limits: Arc<dyn UploadLimitProvider>,
    /// OAuth 2.0 authorization-server runtime for `/v1/oauth/*` (M14, ADR
    /// 0054). `None` when `oauth.enabled = false`, in which case every oauth
    /// handler (and the rate-limiting layer in front of them) returns `404`
    /// — the same "disabled surface" pattern as `search`.
    pub oauth: Option<Arc<OAuthRuntime>>,
    /// One-time first-credential web bootstrap. Present only when the server
    /// was started interactively, the operator explicitly armed it, and the DB
    /// had no accounts or credentials at boot.
    pub bootstrap: Option<BootstrapConfig>,
    /// The management API's operator switch (ADR 0109). On by default, as the
    /// config key is; the binary passes `[server] management_api` through
    /// [`with_management`](Self::with_management).
    pub management: ManagementConfig,
    /// The web client's operator switch (ADR 0116). On by default, as the
    /// config key is; the binary passes `[server] web_client` through
    /// [`with_web_client`](Self::with_web_client).
    pub web_client: WebClientConfig,
    /// Where clients reach this server (`[server] base_path`, ADR 0144). The
    /// router strips it from requests before routing, and the server's own
    /// pages build their URLs from it. Set through
    /// [`with_base_path`](Self::with_base_path), which checks it, and so not
    /// public: setting it directly would skip the check and the relocation.
    pub(crate) base_path: BasePath,
    /// Push provider keys loaded at startup (ADR 0113). Unconfigured when the
    /// operator left `[push]` empty. `GET /v1/status` reads the flags; the
    /// bytes stay here for the process that will send.
    pub push: Arc<PushMaterial>,
    /// Wakes the push router's registration reload after a PUT or DELETE.
    ///
    /// The binary installs the same `Notify` the router waits on. Tests that
    /// never send keep the default, which nobody is waiting on.
    pub push_changed: Arc<Notify>,
}

/// Whether the embedded web client is served (`[server] web_client`, ADR 0116).
/// On in a build without the `embed-web` feature too, where there is nothing
/// to serve and the fallback page says so.
#[derive(Clone)]
pub struct WebClientConfig {
    pub enabled: bool,
    /// What there is to serve: the bundle compiled into this binary, unless a
    /// test supplied its own, relocated to the base path when there is one.
    bundle: Option<Arc<crate::web::Bundle>>,
}

impl Default for WebClientConfig {
    fn default() -> Self {
        Self::new(true)
    }
}

impl WebClientConfig {
    /// The switch, over whatever this binary carries.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            bundle: crate::web::embedded(),
        }
    }

    /// The bundle to serve, when switched on and there is one.
    pub(crate) fn bundle(&self) -> Option<&crate::web::Bundle> {
        self.bundle.as_deref().filter(|_| self.enabled)
    }

    /// Whether this process answers non-API paths with the web client.
    pub fn served(&self) -> bool {
        self.bundle().is_some()
    }
}

/// Whether `/v1/management/*` is served (`[server] management_api`, ADR 0109).
/// Its own type so the gate layer and `GET /v1/status` read one value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementConfig {
    pub enabled: bool,
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone)]
pub struct BootstrapConfig {
    pub allow_remote: bool,
    access_code: String,
    // Independent random binding for this armed bootstrap session. Never
    // derive a persistent verifier from the short human-entered access code.
    native_binding: String,
    failed_url_attempts: Arc<AtomicUsize>,
    pub web_client_url: Option<String>,
    /// The server's base path, copied from [`AppState`] so the pages this
    /// config renders link and post under it.
    base_path: BasePath,
}

pub const BOOTSTRAP_MAX_WRONG_URLS: usize = 6;

/// Why the server cannot serve under its configured base path (ADR 0144).
#[derive(Debug, thiserror::Error)]
pub enum BasePathSetupError {
    #[error(
        "server.base_path {base_path} begins with {segment:?}, which this server already \
         answers at the root; choose a different first segment"
    )]
    Reserved {
        base_path: BasePath,
        segment: String,
    },
    #[error(transparent)]
    WebClient(#[from] crate::web::RelocateError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootstrapAccessCodeError {
    Invalid,
    Locked,
}

/// The bootstrap surface is locked (too many wrong URL attempts). Distinct
/// from [`BootstrapAccessCodeError`] because [`BootstrapConfig::ensure_unlocked`]
/// only ever checks the attempt counter — it never compares a submitted code,
/// so it can never produce an `Invalid` result. Giving it its own
/// single-variant type makes that structural rather than an `unreachable!()`
/// a caller's `match` has to carry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BootstrapLocked;

impl From<BootstrapLocked> for BootstrapAccessCodeError {
    fn from(_: BootstrapLocked) -> Self {
        BootstrapAccessCodeError::Locked
    }
}

impl BootstrapConfig {
    pub fn new(allow_remote: bool, access_code: String, web_client_url: Option<String>) -> Self {
        Self {
            allow_remote,
            access_code,
            native_binding: axon_core::generate_opaque_secret(),
            failed_url_attempts: Arc::new(AtomicUsize::new(0)),
            web_client_url,
            base_path: BasePath::root(),
        }
    }

    /// The server's base path (ADR 0144), which the bootstrap pages build
    /// their form actions, links and web client storage key from.
    pub fn base_path(&self) -> &BasePath {
        &self.base_path
    }

    /// Under `base_path`, so [`url_path`](Self::url_path) includes it before
    /// the config reaches the router. [`AppState::with_bootstrap`] sets the
    /// same value from the state's own base path.
    pub fn with_base_path(mut self, base_path: BasePath) -> Self {
        self.base_path = base_path;
        self
    }

    pub fn access_code(&self) -> &str {
        &self.access_code
    }

    pub(crate) fn native_binding(&self) -> &str {
        &self.native_binding
    }

    /// The bootstrap page's path as a client reaches it, base path included
    /// (`/axon/bootstrap/<code>`). The server answers it with and without the
    /// base, so it works on the server itself and through a proxy alike.
    pub fn url_path(&self) -> String {
        self.base_path
            .join(&format!("/bootstrap/{}", self.access_code))
    }

    pub fn ensure_unlocked(&self) -> Result<(), BootstrapLocked> {
        if self.failed_url_attempts.load(Ordering::Relaxed) >= BOOTSTRAP_MAX_WRONG_URLS {
            Err(BootstrapLocked)
        } else {
            Ok(())
        }
    }

    pub fn failed_url_attempts(&self) -> usize {
        self.failed_url_attempts.load(Ordering::Relaxed)
    }

    pub fn validate_access_code(&self, submitted: &str) -> Result<(), BootstrapAccessCodeError> {
        self.ensure_unlocked()?;
        // Constant-time compare: the 6-attempt lockout already bounds brute
        // force, but the access code is otherwise unhashed and held in
        // memory for the process lifetime, so there's no reason to leak
        // per-byte timing on top of that.
        if constant_time_eq(submitted.as_bytes(), self.access_code.as_bytes()) {
            return Ok(());
        }

        let attempts = self.failed_url_attempts.fetch_add(1, Ordering::Relaxed) + 1;
        if attempts >= BOOTSTRAP_MAX_WRONG_URLS {
            Err(BootstrapAccessCodeError::Locked)
        } else {
            Err(BootstrapAccessCodeError::Invalid)
        }
    }
}

/// Constant-time byte-slice comparison. Always scans both slices in full
/// regardless of where (or whether) they differ, so equality can't be
/// inferred from how long the compare took.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl AppState {
    /// Build the application state from a [`Store`] handle, the sync engine's
    /// live-event sender (see `axon_sync::SyncEngine::live_events`), an
    /// outbound-message [`MessageSender`], an [`AccountLifecycle`], and a
    /// [`VerificationService`].
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Store,
        live: broadcast::Sender<LiveFrame>,
        sender: Arc<dyn MessageSender>,
        lifecycle: Arc<dyn AccountLifecycle>,
        verify: Arc<dyn VerificationService>,
        trust: Arc<dyn SenderTrustService>,
        devices: Arc<dyn DeviceListService>,
        verifier: Arc<dyn TokenVerifier>,
        media: Arc<dyn MediaProxy>,
        search: Option<Arc<dyn SearchQuery>>,
    ) -> Self {
        Self {
            store,
            live,
            sender,
            ephemeral: Arc::new(NoopEphemeralSender),
            membership: Arc::new(NoopMembershipSender),
            room_entry: Arc::new(NoopRoomEntrySender),
            room_settings: Arc::new(NoopRoomSettingsSender),
            image_packs: Arc::new(NoopImagePackSender),
            power_levels: Arc::new(NoopPowerLevelsSender),
            notification_settings: Arc::new(NoopNotificationSettingsSender),
            account_actions: Arc::new(NoopAccountActionsSender),
            lifecycle,
            matrix_oauth_acquire: Arc::new(NoopMatrixOAuthQrAcquire),
            matrix_oauth_browser: Arc::new(NoopMatrixOAuthBrowser),
            matrix_oauth_grant: Arc::new(NoopMatrixOAuthQrGrant),
            verify,
            trust,
            room_identity: None,
            linked_events: Arc::new(crate::linked_events::NoLinkedEventSource),
            kept_media: Arc::new(crate::linked_events::KeptMedia::default()),
            stream_tickets: Arc::new(crate::stream_tickets::StreamTickets::default()),
            devices,
            verifier,
            ws_revalidation_interval: DEFAULT_WS_REVALIDATION_INTERVAL,
            ws_heartbeat_interval: DEFAULT_WS_HEARTBEAT_INTERVAL,
            media,
            member_profiles: Arc::new(NoopMemberProfileService),
            uploads: Arc::new(DisabledStagedUploads),
            send_thumbnailer: None,
            media_sends: None,
            preview_generator: Arc::new(crate::preview_generation::DisabledPreviewGenerator),
            search,
            backfill_status: Arc::new(NoBackfillStatus),
            build_info: BuildInfo::default(),
            sync_status: Arc::new(NoSyncStatus),
            homeserver_status: Arc::new(NoHomeserverStatus),
            room_details: Arc::new(crate::room_details::NoRoomDetailAcquisition),
            sync_state: Arc::new(NoSyncState),
            backup_state: Arc::new(NoBackupState),
            upload_limits: Arc::new(NoUploadLimit),
            oauth: None,
            bootstrap: None,
            management: ManagementConfig::default(),
            web_client: WebClientConfig::default(),
            base_path: BasePath::root(),
            push: Arc::new(PushMaterial::unconfigured()),
            push_changed: Arc::new(Notify::new()),
        }
    }

    /// Override the `/v1/ws` token-revalidation cadence. Production uses the
    /// default; tests set a short interval to exercise revocation of a live
    /// socket without waiting the full default.
    pub fn with_ws_revalidation_interval(mut self, interval: Duration) -> Self {
        self.ws_revalidation_interval = interval;
        self
    }

    /// Override the `/v1/ws` heartbeat cadence. Production uses the default;
    /// tests set a short interval to observe beats without waiting 20 s.
    pub fn with_ws_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.ws_heartbeat_interval = interval;
        self
    }

    /// Inject the backfill status provider (`GET /v1/status`). The binary calls
    /// this with an adapter over the sync engine's `BackfillHealth`; tests that
    /// don't care keep the default no-op provider.
    pub fn with_backfill_status(mut self, provider: Arc<dyn BackfillStatusProvider>) -> Self {
        self.backfill_status = provider;
        self
    }

    /// Inject the running binary's build identity (`GET /v1/status`). The
    /// binary calls this with its own `CARGO_PKG_VERSION`/`AXON_GIT_HASH`/etc
    /// (the same values it logs in the "axon starting" line); tests that
    /// don't care keep the default empty strings.
    pub fn with_build_info(mut self, build_info: BuildInfo) -> Self {
        self.build_info = build_info;
        self
    }

    /// Inject the sync-status provider (`GET /v1/status`). The binary calls this
    /// with an adapter over the sync engine's `SyncHealth`; tests that don't care
    /// keep the default no-op (empty) provider.
    pub fn with_sync_status(mut self, provider: Arc<dyn SyncStatusProvider>) -> Self {
        self.sync_status = provider;
        self
    }

    /// Inject the homeserver load-gate status provider (`GET /v1/status`, ADR
    /// 0122). The binary calls this with an adapter over the sync engine's
    /// `HomeserverGates`; tests that don't care keep the default (empty) one.
    pub fn with_homeserver_status(mut self, provider: Arc<dyn HomeserverStatusProvider>) -> Self {
        self.homeserver_status = provider;
        self
    }

    /// Inject the room-detail acquisition port (ADR 0126). The binary calls
    /// this with an adapter over the sync engine's acquisition workers; tests
    /// that don't care keep the default, which acquires nothing.
    pub fn with_room_detail_acquisition(
        mut self,
        acquirer: Arc<dyn crate::room_details::RoomDetailAcquirer>,
    ) -> Self {
        self.room_details = acquirer;
        self
    }

    /// Inject the account sync-readiness provider (`AccountDto.sync_state`,
    /// `account.sync_state` WS frame; ADR 0030, issue #241). The binary calls
    /// this with an adapter over the sync engine's `SyncHealth`; tests that
    /// don't care keep the default no-op (`"connecting"`) provider.
    pub fn with_sync_state(mut self, provider: Arc<dyn SyncStateProvider>) -> Self {
        self.sync_state = provider;
        self
    }

    /// Inject the megolm-backup snapshot provider (`AccountDto.backup`;
    /// ADR 0098). The binary calls this with an adapter over the sync engine;
    /// tests that don't care keep the default unknown snapshot.
    pub fn with_backup_state(mut self, provider: Arc<dyn BackupStateProvider>) -> Self {
        self.backup_state = provider;
        self
    }

    /// Inject the effective upload-limit provider
    /// (`AccountDto.media_upload_limit`; ADR 0143 section 6). Tests that don't
    /// care keep the default, which advertises no limit.
    pub fn with_upload_limits(mut self, provider: Arc<dyn UploadLimitProvider>) -> Self {
        self.upload_limits = provider;
        self
    }

    /// Inject the Matrix OAuth QR account-acquisition driver.
    pub fn with_matrix_oauth_acquire(
        mut self,
        service: Arc<dyn MatrixOAuthQrAcquireService>,
    ) -> Self {
        self.matrix_oauth_acquire = service;
        self
    }

    /// Inject the Matrix OAuth browser sign-in driver.
    pub fn with_matrix_oauth_browser(
        mut self,
        service: Arc<dyn MatrixOAuthBrowserService>,
    ) -> Self {
        self.matrix_oauth_browser = service;
        self
    }

    /// Inject the account-scoped Matrix OAuth QR login-grant driver.
    pub fn with_matrix_oauth_grant(mut self, service: Arc<dyn MatrixOAuthQrGrantService>) -> Self {
        self.matrix_oauth_grant = service;
        self
    }

    /// Inject the opt-in homeserver preview generator.
    pub fn with_preview_generator(mut self, generator: Arc<dyn crate::PreviewGenerator>) -> Self {
        self.preview_generator = generator;
        self
    }

    /// Inject the staged-upload service (`POST`/`DELETE media/uploads`). The
    /// binary calls this with the filesystem-backed implementation; tests that
    /// don't touch the route keep the default disabled stub.
    pub fn with_staged_uploads(mut self, uploads: Arc<dyn StagedUploadService>) -> Self {
        self.uploads = uploads;
        self
    }

    /// Serve asynchronous media sends through `sends`, which the binary
    /// started after boot recovery.
    pub fn with_media_sends(mut self, sends: Arc<crate::MediaSends>) -> Self {
        self.media_sends = Some(sends);
        self
    }

    /// Inject the image inspector used by staged media sends.
    pub fn with_send_thumbnailer(mut self, service: Arc<dyn crate::SendThumbnailer>) -> Self {
        self.send_thumbnailer = Some(service);
        self
    }

    /// Inject the ephemeral-outbound port (read receipts, typing notices;
    /// ADR 0067 / ADR 0068 M19a). The binary calls this with an adapter over
    /// the sync engine's gateway, same as `sender`; tests that don't touch
    /// these routes keep the default no-op.
    pub fn with_ephemeral(mut self, ephemeral: Arc<dyn EphemeralSender>) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    /// Inject the room-membership port (leave/forget/invite/kick/ban/unban;
    /// ADR 0068 M19b). The binary calls this with an adapter over the sync
    /// engine's gateway, same as `sender`; tests that don't touch these routes
    /// keep the default no-op.
    pub fn with_membership(mut self, membership: Arc<dyn MembershipSender>) -> Self {
        self.membership = membership;
        self
    }

    /// Inject the room-entry port (join/knock/create_room/create_dm;
    /// ADR 0068 M19c). The binary calls this with an adapter over the sync
    /// engine's gateway, same as `sender`; tests that don't touch these
    /// routes keep the default no-op.
    pub fn with_room_entry(mut self, room_entry: Arc<dyn RoomEntrySender>) -> Self {
        self.room_entry = room_entry;
        self
    }

    /// Inject the real image-pack port (the sync gateway) in the binary.
    pub fn with_image_packs(mut self, image_packs: Arc<dyn ImagePackSender>) -> Self {
        self.image_packs = image_packs;
        self
    }

    /// Inject the room-settings port (name/topic/avatar/tags; ADR 0068
    /// M19d). The binary calls this with an adapter over the sync engine's
    /// gateway, same as `sender`; tests that don't touch these routes keep
    /// the default no-op.
    pub fn with_room_settings(mut self, room_settings: Arc<dyn RoomSettingsSender>) -> Self {
        self.room_settings = room_settings;
        self
    }

    /// Inject the power-levels port (ADR 0068 M19e). The binary calls this
    /// with an adapter over the sync engine's gateway, same as `sender`;
    /// tests that don't touch these routes keep the default no-op.
    pub fn with_power_levels(mut self, power_levels: Arc<dyn PowerLevelsSender>) -> Self {
        self.power_levels = power_levels;
        self
    }

    /// Inject the notification-settings port (ADR 0145 § 1). The binary
    /// calls this with an adapter over the sync engine's gateway; tests that
    /// don't touch these routes keep the default no-op.
    pub fn with_notification_settings(
        mut self,
        notification_settings: Arc<dyn NotificationSettingsSender>,
    ) -> Self {
        self.notification_settings = notification_settings;
        self
    }

    /// Inject the account-actions port (profile, ignore list, directory
    /// search; ADR 0068 M19f). The binary calls this with an adapter over
    /// the sync engine's gateway, same as `sender`; tests that don't touch
    /// these routes keep the default no-op.
    pub fn with_account_actions(mut self, account_actions: Arc<dyn AccountActionsSender>) -> Self {
        self.account_actions = account_actions;
        self
    }

    /// Inject the linked-event port (ADR 0138 section 3).
    pub fn with_linked_events(
        mut self,
        source: Arc<dyn crate::linked_events::LinkedEventSource>,
    ) -> Self {
        self.linked_events = source;
        self
    }

    /// Inject the room-member identity service.
    pub fn with_room_identity(mut self, service: Arc<dyn RoomIdentityService>) -> Self {
        self.room_identity = Some(service);
        self
    }

    /// Inject cached room-member profile enrichment for `/members`.
    pub fn with_member_profiles(mut self, profiles: Arc<dyn MemberProfileService>) -> Self {
        self.member_profiles = profiles;
        self
    }

    /// Enable `/v1/oauth/*` with the given runtime. The binary calls this
    /// only when `oauth.enabled = true`; tests that don't care leave the
    /// default `None` (every oauth route 404s).
    pub fn with_oauth(mut self, oauth: Arc<OAuthRuntime>) -> Self {
        self.oauth = Some(oauth);
        self
    }

    /// Set whether the management API is served. The binary calls this with
    /// `[server] management_api`; tests that don't care keep it enabled.
    pub fn with_management(mut self, enabled: bool) -> Self {
        self.management = ManagementConfig { enabled };
        self
    }

    /// Set whether the embedded web client is served. The binary calls this
    /// with `[server] web_client`.
    pub fn with_web_client(mut self, enabled: bool) -> Self {
        self.web_client.enabled = enabled;
        self
    }

    /// Install the push keys loaded at startup. The binary calls this after
    /// reading `[push]`. Tests that don't care leave both providers off.
    pub fn with_push(mut self, push: PushMaterial) -> Self {
        self.push = Arc::new(push);
        self
    }

    /// Install the notify the push router waits on. PUT and DELETE fire it
    /// after a registration change so the in-memory snapshot reloads.
    pub fn with_push_changed(mut self, changed: Arc<Notify>) -> Self {
        self.push_changed = changed;
        self
    }

    /// Serve `bundle` as the web client instead of whatever this binary
    /// carries. A test seam: the router's behavior with a bundle should not
    /// depend on the `embed-web` feature or on a built `clients/web/dist`.
    /// [`with_web_client`](Self::with_web_client) still decides whether it is
    /// served. Call it before [`with_base_path`](Self::with_base_path), which
    /// relocates whatever bundle is installed.
    #[doc(hidden)]
    pub fn with_web_client_bundle(mut self, bundle: &'static crate::web::Bundle) -> Self {
        debug_assert!(
            self.base_path.is_root(),
            "install the bundle before the base path, which relocates it"
        );
        self.web_client.bundle = Some(Arc::new(bundle.clone()));
        self
    }

    /// Serve under `base_path` (ADR 0144). Call it after
    /// [`with_web_client`](Self::with_web_client), because it relocates the
    /// web client only when that is served.
    ///
    /// Refused when the base's first segment is one this server answers at
    /// the root (section 1), and, when the web client is served, when its
    /// `index.html` cannot be relocated (section 6): both are startup errors
    /// that name the cause rather than a blank page or a shadowed route later.
    pub fn with_base_path(mut self, base_path: BasePath) -> Result<Self, BasePathSetupError> {
        if let Some(segment) = base_path.first_segment() {
            let reserved = crate::reserved_root_segments(self.web_client.bundle.as_deref());
            if reserved.contains(segment) {
                let segment = segment.to_owned();
                return Err(BasePathSetupError::Reserved { base_path, segment });
            }
        }
        if let Some(bundle) = self.web_client.bundle() {
            let relocated = bundle.relocate(&base_path)?;
            self.web_client.bundle = Some(Arc::new(relocated));
        }
        if let Some(bootstrap) = &mut self.bootstrap {
            bootstrap.base_path = base_path.clone();
        }
        self.base_path = base_path;
        Ok(self)
    }

    /// Arm the one-time first-credential web bootstrap.
    pub fn with_bootstrap(mut self, mut bootstrap: BootstrapConfig) -> Self {
        bootstrap.base_path = self.base_path.clone();
        self.bootstrap = Some(bootstrap);
        self
    }
}

/// The default `ephemeral` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_ephemeral`] replaces it with a real adapter.
struct NoopEphemeralSender;

#[async_trait::async_trait]
impl EphemeralSender for NoopEphemeralSender {
    async fn send_read_receipt(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _event_id: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "ephemeral-outbound port is not configured".to_owned(),
        ))
    }

    async fn mark_room_read(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _time_left: std::time::Duration,
    ) -> Result<String, SendError> {
        Err(SendError::Unavailable(
            "ephemeral-outbound port is not configured".to_owned(),
        ))
    }

    async fn send_typing_notice(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _typing: bool,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "ephemeral-outbound port is not configured".to_owned(),
        ))
    }
}

/// The default `membership` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_membership`] replaces it with a real adapter.
struct NoopMembershipSender;

#[async_trait::async_trait]
impl MembershipSender for NoopMembershipSender {
    async fn leave(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
    ) -> Result<LeaveOutcome, SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }

    async fn forget(&self, _account_id: uuid::Uuid, _room_id: &str) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }

    async fn invite(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _user_id: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }

    async fn kick(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<&str>,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }

    async fn ban(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<&str>,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }

    async fn unban(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<&str>,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "membership port is not configured".to_owned(),
        ))
    }
}

/// The default `room_entry` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_room_entry`] replaces it with a real adapter.
struct NoopRoomEntrySender;

#[async_trait::async_trait]
impl RoomEntrySender for NoopRoomEntrySender {
    async fn join(
        &self,
        _account_id: uuid::Uuid,
        _room_id_or_alias: &str,
        _server_names: &[String],
    ) -> Result<String, SendError> {
        Err(SendError::Unavailable(
            "room-entry port is not configured".to_owned(),
        ))
    }

    async fn knock(
        &self,
        _account_id: uuid::Uuid,
        _room_id_or_alias: &str,
        _reason: Option<&str>,
        _server_names: &[String],
    ) -> Result<String, SendError> {
        Err(SendError::Unavailable(
            "room-entry port is not configured".to_owned(),
        ))
    }

    async fn create_room(
        &self,
        _account_id: uuid::Uuid,
        _request: axon_core::CreateRoomRequest,
    ) -> Result<String, SendError> {
        Err(SendError::Unavailable(
            "room-entry port is not configured".to_owned(),
        ))
    }

    async fn create_dm(
        &self,
        _account_id: uuid::Uuid,
        _user_id: &str,
    ) -> Result<String, SendError> {
        Err(SendError::Unavailable(
            "room-entry port is not configured".to_owned(),
        ))
    }
}

/// The default `room_settings` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_room_settings`] replaces it with a real adapter.
struct NoopRoomSettingsSender;

#[async_trait::async_trait]
impl RoomSettingsSender for NoopRoomSettingsSender {
    async fn set_name(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _name: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn set_topic(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _topic: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn set_avatar(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _attachment: axon_core::MediaAttachment,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn remove_avatar(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn set_tag(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _tag: &str,
        _order: Option<f64>,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn remove_tag(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _tag: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }

    async fn set_direct(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _direct: bool,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "room-settings port is not configured".to_owned(),
        ))
    }
}

/// The default `image_packs` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_image_packs`] replaces it with a real adapter.
struct NoopImagePackSender;

impl NoopImagePackSender {
    fn unavailable() -> SendError {
        SendError::Unavailable("image-pack port is not configured".to_owned())
    }
}

#[async_trait::async_trait]
impl ImagePackSender for NoopImagePackSender {
    async fn create(
        &self,
        _account_id: uuid::Uuid,
        _pack: axon_core::image_pack::edit::NewPack,
    ) -> Result<axon_core::image_pack::edit::WrittenPack, SendError> {
        Err(Self::unavailable())
    }

    async fn edit(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _state_key: &str,
        _edit: axon_core::image_pack::edit::PackEdit,
    ) -> Result<axon_core::image_pack::edit::WrittenPack, SendError> {
        Err(Self::unavailable())
    }

    async fn delete(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _state_key: &str,
    ) -> Result<(), SendError> {
        Err(Self::unavailable())
    }

    async fn set_enabled(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _state_key: &str,
        _enabled: bool,
    ) -> Result<(), SendError> {
        Err(Self::unavailable())
    }

    async fn upload_image(
        &self,
        _account_id: uuid::Uuid,
        _image: axon_core::image_pack::edit::PackUpload,
    ) -> Result<String, SendError> {
        Err(Self::unavailable())
    }

    async fn permissions(
        &self,
        _account_id: uuid::Uuid,
        _room_ids: &[String],
    ) -> std::collections::HashMap<String, axon_core::image_pack::edit::PackPermissions> {
        std::collections::HashMap::new()
    }
}

/// The default `power_levels` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_power_levels`] replaces it with a real adapter.
struct NoopPowerLevelsSender;

#[async_trait::async_trait]
impl PowerLevelsSender for NoopPowerLevelsSender {
    async fn set_power_levels(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _changes: axon_core::PowerLevelChanges,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "power-levels port is not configured".to_owned(),
        ))
    }

    async fn power_levels(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
    ) -> Result<axon_core::ResolvedPowerLevels, SendError> {
        Err(SendError::Unavailable(
            "power-levels port is not configured".to_owned(),
        ))
    }
}

/// The default `notification_settings` port when the binary hasn't injected
/// one: [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_notification_settings`] replaces it with a real adapter.
struct NoopNotificationSettingsSender;

impl NoopNotificationSettingsSender {
    fn unavailable() -> SendError {
        SendError::Unavailable("notification-settings port is not configured".to_owned())
    }
}

#[async_trait::async_trait]
impl NotificationSettingsSender for NoopNotificationSettingsSender {
    async fn room_notification_mode(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
    ) -> Result<axon_core::RoomNotificationState, SendError> {
        Err(Self::unavailable())
    }

    async fn set_room_notification_mode(
        &self,
        _account_id: uuid::Uuid,
        _room_id: &str,
        _setting: axon_core::RoomNotificationSetting,
    ) -> Result<axon_core::RoomNotificationState, SendError> {
        Err(Self::unavailable())
    }

    async fn notification_settings(
        &self,
        _account_id: uuid::Uuid,
    ) -> Result<axon_core::AccountNotificationSettings, SendError> {
        Err(Self::unavailable())
    }

    async fn set_notification_settings(
        &self,
        _account_id: uuid::Uuid,
        _change: axon_core::AccountNotificationSettingsChange,
    ) -> Result<axon_core::AccountNotificationSettings, SendError> {
        Err(Self::unavailable())
    }
}

/// The default `account_actions` port when the binary hasn't injected one:
/// [`AppState::new`] always sets this, and only a caller invoking
/// [`AppState::with_account_actions`] replaces it with a real adapter.
struct NoopAccountActionsSender;

#[async_trait::async_trait]
impl AccountActionsSender for NoopAccountActionsSender {
    async fn set_display_name(
        &self,
        _account_id: uuid::Uuid,
        _display_name: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn set_avatar(
        &self,
        _account_id: uuid::Uuid,
        _attachment: axon_core::MediaAttachment,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn remove_avatar(&self, _account_id: uuid::Uuid) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn user_profile(
        &self,
        _account_id: uuid::Uuid,
        _user_id: &str,
    ) -> Result<axon_core::MatrixProfile, SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn ignore_user(&self, _account_id: uuid::Uuid, _user_id: &str) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn unignore_user(
        &self,
        _account_id: uuid::Uuid,
        _user_id: &str,
    ) -> Result<(), SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }

    async fn public_rooms(
        &self,
        _account_id: uuid::Uuid,
        _query: axon_core::PublicRoomsQuery,
    ) -> Result<axon_core::PublicRoomsPage, SendError> {
        Err(SendError::Unavailable(
            "account-actions port is not configured".to_owned(),
        ))
    }
}

struct DisabledStagedUploads;

#[async_trait::async_trait]
impl StagedUploadService for DisabledStagedUploads {
    async fn stage_upload(
        &self,
        _request: StageUploadRequest,
        _body: UploadStream,
    ) -> Result<StagedUpload, StageUploadError> {
        Err(StageUploadError::Internal(
            "staged upload service is not configured".to_owned(),
        ))
    }

    async fn delete_upload(
        &self,
        _account_id: uuid::Uuid,
        _upload_id: uuid::Uuid,
    ) -> Result<(), StageUploadError> {
        Err(StageUploadError::Internal(
            "staged upload service is not configured".to_owned(),
        ))
    }

    async fn claim_upload(
        &self,
        _account_id: uuid::Uuid,
        _upload_id: uuid::Uuid,
    ) -> Result<crate::uploads::ClaimedUpload, StageUploadError> {
        Err(StageUploadError::Internal(
            "staged upload service is not configured".to_owned(),
        ))
    }

    async fn complete_upload(
        &self,
        _account_id: uuid::Uuid,
        _upload_id: uuid::Uuid,
    ) -> Result<(), StageUploadError> {
        Err(StageUploadError::Internal(
            "staged upload service is not configured".to_owned(),
        ))
    }

    async fn release_upload(
        &self,
        _account_id: uuid::Uuid,
        _upload_id: uuid::Uuid,
    ) -> Result<(), StageUploadError> {
        Err(StageUploadError::Internal(
            "staged upload service is not configured".to_owned(),
        ))
    }
}

impl FromRef<AppState> for WebClientConfig {
    fn from_ref(state: &AppState) -> WebClientConfig {
        state.web_client.clone()
    }
}

impl FromRef<AppState> for BasePath {
    fn from_ref(state: &AppState) -> BasePath {
        state.base_path.clone()
    }
}

impl FromRef<AppState> for ManagementConfig {
    fn from_ref(state: &AppState) -> ManagementConfig {
        state.management
    }
}

impl FromRef<AppState> for Arc<PushMaterial> {
    fn from_ref(state: &AppState) -> Arc<PushMaterial> {
        Arc::clone(&state.push)
    }
}

impl FromRef<AppState> for Arc<Notify> {
    fn from_ref(state: &AppState) -> Arc<Notify> {
        Arc::clone(&state.push_changed)
    }
}

impl FromRef<AppState> for Arc<dyn crate::room_details::RoomDetailAcquirer> {
    fn from_ref(state: &AppState) -> Self {
        state.room_details.clone()
    }
}

impl FromRef<AppState> for Store {
    fn from_ref(state: &AppState) -> Store {
        state.store.clone()
    }
}

impl FromRef<AppState> for broadcast::Sender<LiveFrame> {
    fn from_ref(state: &AppState) -> broadcast::Sender<LiveFrame> {
        state.live.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MessageSender> {
    fn from_ref(state: &AppState) -> Arc<dyn MessageSender> {
        state.sender.clone()
    }
}

impl FromRef<AppState> for Option<Arc<crate::MediaSends>> {
    fn from_ref(state: &AppState) -> Self {
        state.media_sends.clone()
    }
}

impl FromRef<AppState> for Option<Arc<dyn crate::SendThumbnailer>> {
    fn from_ref(state: &AppState) -> Self {
        state.send_thumbnailer.clone()
    }
}

impl FromRef<AppState> for Arc<dyn EphemeralSender> {
    fn from_ref(state: &AppState) -> Arc<dyn EphemeralSender> {
        state.ephemeral.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MembershipSender> {
    fn from_ref(state: &AppState) -> Arc<dyn MembershipSender> {
        state.membership.clone()
    }
}

impl FromRef<AppState> for Arc<dyn RoomEntrySender> {
    fn from_ref(state: &AppState) -> Arc<dyn RoomEntrySender> {
        state.room_entry.clone()
    }
}

impl FromRef<AppState> for Arc<dyn ImagePackSender> {
    fn from_ref(state: &AppState) -> Self {
        state.image_packs.clone()
    }
}

impl FromRef<AppState> for Arc<dyn RoomSettingsSender> {
    fn from_ref(state: &AppState) -> Arc<dyn RoomSettingsSender> {
        state.room_settings.clone()
    }
}

impl FromRef<AppState> for Arc<dyn NotificationSettingsSender> {
    fn from_ref(state: &AppState) -> Arc<dyn NotificationSettingsSender> {
        state.notification_settings.clone()
    }
}

impl FromRef<AppState> for Arc<dyn PowerLevelsSender> {
    fn from_ref(state: &AppState) -> Arc<dyn PowerLevelsSender> {
        state.power_levels.clone()
    }
}

impl FromRef<AppState> for Arc<dyn AccountActionsSender> {
    fn from_ref(state: &AppState) -> Arc<dyn AccountActionsSender> {
        state.account_actions.clone()
    }
}

impl FromRef<AppState> for Arc<dyn AccountLifecycle> {
    fn from_ref(state: &AppState) -> Arc<dyn AccountLifecycle> {
        state.lifecycle.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MatrixOAuthQrAcquireService> {
    fn from_ref(state: &AppState) -> Arc<dyn MatrixOAuthQrAcquireService> {
        state.matrix_oauth_acquire.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MatrixOAuthBrowserService> {
    fn from_ref(state: &AppState) -> Arc<dyn MatrixOAuthBrowserService> {
        state.matrix_oauth_browser.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MatrixOAuthQrGrantService> {
    fn from_ref(state: &AppState) -> Arc<dyn MatrixOAuthQrGrantService> {
        state.matrix_oauth_grant.clone()
    }
}

impl FromRef<AppState> for Arc<dyn VerificationService> {
    fn from_ref(state: &AppState) -> Arc<dyn VerificationService> {
        state.verify.clone()
    }
}

impl FromRef<AppState> for Option<Arc<dyn RoomIdentityService>> {
    fn from_ref(state: &AppState) -> Self {
        state.room_identity.clone()
    }
}

impl FromRef<AppState> for Arc<dyn SenderTrustService> {
    fn from_ref(state: &AppState) -> Arc<dyn SenderTrustService> {
        state.trust.clone()
    }
}

impl FromRef<AppState> for Arc<dyn crate::linked_events::LinkedEventSource> {
    fn from_ref(state: &AppState) -> Arc<dyn crate::linked_events::LinkedEventSource> {
        state.linked_events.clone()
    }
}

impl FromRef<AppState> for Arc<crate::linked_events::KeptMedia> {
    fn from_ref(state: &AppState) -> Arc<crate::linked_events::KeptMedia> {
        state.kept_media.clone()
    }
}

impl FromRef<AppState> for Arc<crate::stream_tickets::StreamTickets> {
    fn from_ref(state: &AppState) -> Arc<crate::stream_tickets::StreamTickets> {
        state.stream_tickets.clone()
    }
}

impl FromRef<AppState> for Arc<dyn DeviceListService> {
    fn from_ref(state: &AppState) -> Arc<dyn DeviceListService> {
        state.devices.clone()
    }
}

impl FromRef<AppState> for Arc<dyn TokenVerifier> {
    fn from_ref(state: &AppState) -> Arc<dyn TokenVerifier> {
        state.verifier.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MediaProxy> {
    fn from_ref(state: &AppState) -> Arc<dyn MediaProxy> {
        state.media.clone()
    }
}

impl FromRef<AppState> for Arc<dyn MemberProfileService> {
    fn from_ref(state: &AppState) -> Arc<dyn MemberProfileService> {
        state.member_profiles.clone()
    }
}

impl FromRef<AppState> for Arc<dyn crate::PreviewGenerator> {
    fn from_ref(state: &AppState) -> Self {
        state.preview_generator.clone()
    }
}

impl FromRef<AppState> for Arc<dyn StagedUploadService> {
    fn from_ref(state: &AppState) -> Arc<dyn StagedUploadService> {
        state.uploads.clone()
    }
}

impl FromRef<AppState> for Option<Arc<dyn SearchQuery>> {
    fn from_ref(state: &AppState) -> Option<Arc<dyn SearchQuery>> {
        state.search.clone()
    }
}

impl FromRef<AppState> for Arc<dyn BackfillStatusProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn BackfillStatusProvider> {
        state.backfill_status.clone()
    }
}

impl FromRef<AppState> for BuildInfo {
    fn from_ref(state: &AppState) -> BuildInfo {
        state.build_info.clone()
    }
}

impl FromRef<AppState> for Arc<dyn SyncStatusProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn SyncStatusProvider> {
        state.sync_status.clone()
    }
}

impl FromRef<AppState> for Arc<dyn HomeserverStatusProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn HomeserverStatusProvider> {
        state.homeserver_status.clone()
    }
}

impl FromRef<AppState> for Arc<dyn SyncStateProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn SyncStateProvider> {
        state.sync_state.clone()
    }
}

impl FromRef<AppState> for Arc<dyn BackupStateProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn BackupStateProvider> {
        state.backup_state.clone()
    }
}

impl FromRef<AppState> for Arc<dyn UploadLimitProvider> {
    fn from_ref(state: &AppState) -> Arc<dyn UploadLimitProvider> {
        state.upload_limits.clone()
    }
}

impl FromRef<AppState> for Option<Arc<OAuthRuntime>> {
    fn from_ref(state: &AppState) -> Option<Arc<OAuthRuntime>> {
        state.oauth.clone()
    }
}

impl FromRef<AppState> for Option<BootstrapConfig> {
    fn from_ref(state: &AppState) -> Option<BootstrapConfig> {
        state.bootstrap.clone()
    }
}

/// The `/v1/ws` token-revalidation cadence, extracted as router state by the
/// WebSocket handler.
#[derive(Clone, Copy)]
pub struct WsRevalidationInterval(pub Duration);

impl FromRef<AppState> for WsRevalidationInterval {
    fn from_ref(state: &AppState) -> WsRevalidationInterval {
        WsRevalidationInterval(state.ws_revalidation_interval)
    }
}

/// The `/v1/ws` heartbeat cadence, extracted as router state by the WebSocket
/// handler.
#[derive(Clone, Copy)]
pub struct WsHeartbeatInterval(pub Duration);

impl FromRef<AppState> for WsHeartbeatInterval {
    fn from_ref(state: &AppState) -> WsHeartbeatInterval {
        WsHeartbeatInterval(state.ws_heartbeat_interval)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        constant_time_eq, BootstrapAccessCodeError, BootstrapConfig, BOOTSTRAP_MAX_WRONG_URLS,
    };

    #[test]
    fn constant_time_eq_matches_equality() {
        assert!(constant_time_eq(b"ABC234", b"ABC234"));
        assert!(!constant_time_eq(b"ABC234", b"WRONG2"));
        assert!(!constant_time_eq(b"ABC234", b"ABC23"));
        assert!(!constant_time_eq(b"", b"ABC234"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn bootstrap_access_code_locks_after_six_wrong_attempts() {
        let bootstrap = BootstrapConfig::new(false, "ABC234".to_owned(), None);

        for _ in 0..(BOOTSTRAP_MAX_WRONG_URLS - 1) {
            assert_eq!(
                bootstrap.validate_access_code("WRONG2"),
                Err(BootstrapAccessCodeError::Invalid)
            );
            assert_eq!(bootstrap.validate_access_code("ABC234"), Ok(()));
        }

        assert_eq!(
            bootstrap.validate_access_code("WRONG2"),
            Err(BootstrapAccessCodeError::Locked)
        );
        assert_eq!(
            bootstrap.validate_access_code("ABC234"),
            Err(BootstrapAccessCodeError::Locked)
        );
    }
}
