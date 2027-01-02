//! Axon binary — wires all crates together and owns the process.
//!
//! With no subcommand it runs the server. Boot sequence: load config, initialize
//! tracing, connect the store (running migrations), build the router, then serve
//! until a shutdown signal arrives. The `token` subcommand (M7b) is a short-lived
//! DB-only path for managing client bearer tokens — see [`token`]. The `init`
//! subcommand (M13) generates a starter config on first run — see [`init`].
//! `anyhow` is used here at the binary boundary; library crates use `thiserror`.

// Newer compilers need more than the default depth of 128 to prove the adapters'
// `Send`/`Sync` bounds. Without this, 1.98 fails to build the crate ("queries overflow
// the depth limit", in `gateway.rs`), and nightly's new trait solver warns
// (`recursion_depth_exceeding_limit`, due to become a hard error). #1363
#![recursion_limit = "256"]

mod cli;
#[cfg(feature = "dev-tools")]
mod db;
mod devices;
mod gateway;
mod image_send;
mod init;
mod inline_media;
mod lifecycle;
mod linked_events;
mod matrix_oauth_acquire;
mod matrix_oauth_browser;
mod matrix_oauth_grant;
mod media;
mod member_profiles;
mod oauth;
mod pack_image;
mod pem;
mod preview_generation;
mod push;
mod room_identity;
mod search;
mod send_thumbnail;
mod staging_budget;
mod status;
mod token;
mod trust;
mod uploads;
mod utd;
mod verification;

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axon_core::Config;
use axon_store::Store;
use axon_sync::SyncEngine;
use clap::Parser;
use rand::Rng;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use crate::cli::{Cli, Command};
use crate::devices::DeviceAdapter;
use crate::gateway::{GatewayAdapter, GatewayTimeouts};
use crate::lifecycle::LifecycleAdapter;
use crate::linked_events::LinkedEventAdapter;
use crate::matrix_oauth_acquire::MatrixOAuthAcquireAdapter;
use crate::matrix_oauth_browser::MatrixOAuthBrowserAdapter;
use crate::matrix_oauth_grant::MatrixOAuthGrantAdapter;
use crate::media::CachingMediaProxy;
use crate::member_profiles::MemberProfileAdapter;
use crate::trust::TrustAdapter;
use crate::uploads::FilesystemStagedUploads;
use crate::verification::VerificationAdapter;

const SEARCH_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const BOOTSTRAP_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env if present. Silently skipped when the file doesn't exist so
    // container / CI deployments that rely purely on environment variables
    // continue to work unchanged.
    let _ = dotenvy::dotenv();

    let cli = Cli::parse();

    // `init` generates config, and `utd` is an API client for a running server;
    // both must run before this process tries to load its own server config.
    if let Some(command) = &cli.command {
        match command {
            Command::Init(args) => return init::run(args, cli.config.as_deref()).await,
            Command::Utd { action } => return utd::run(action).await,
            _ => {}
        }
    }

    // Config first, so we know how to configure logging. A `--config` flag (if
    // given) takes precedence over `AXON_CONFIG` / convention discovery.
    let config = match Config::load_from(cli.config.as_deref()) {
        Ok(config) => config,
        Err(err) => {
            // First-run sugar: bare `axon` with no configuration anywhere, on an
            // interactive terminal, offers to generate one (delegating to the same
            // `init` routine). Every other case — a subcommand, an explicit
            // `--config`, a config file present but broken, or no TTY — fails fast,
            // and never blocks a headless boot on a prompt (ADR 0051).
            let discovered = match Config::discover_config_path() {
                Ok(path) => path,
                Err(_) => return Err(err).context("loading configuration"),
            };
            let unconfigured =
                discovered.is_none() && cli.config.is_none() && !config_env_present();
            // A packaged install seen by a user who cannot read its config is not
            // an unconfigured machine: say whose config it is instead of offering
            // to generate a second one, with a second `store_key`. The test is
            // "no database URL from anywhere", not `unconfigured`, because an
            // unrelated `AXON_*` variable (a client's `AXON_BASE_URL`, say) does
            // not make up for the file this user cannot read.
            if discovered.is_none() && cli.config.is_none() && !database_url_env_present() {
                if let Some(path) = Config::unreadable_system_config() {
                    return Err(axon_core::ConfigError::UnreadableSystemConfig(path))
                        .context("loading configuration");
                }
            }
            let first_run = cli.command.is_none() && unconfigured && std::io::stdin().is_terminal();
            if first_run {
                match init::offer_on_first_run(cli.config.as_deref()).await? {
                    Some(config) => config,
                    None => return Err(err).context("loading configuration"),
                }
            } else if unconfigured {
                return Err(err).context(
                    "no configuration found. Run `axon init` to create one, or set the database \
                     URL via DATABASE_URL / AXON_DATABASE__URL. See axon.toml.example for the \
                     full reference.",
                );
            } else {
                return Err(err).context("loading configuration");
            }
        }
    };

    init_tracing(&config.log.level);

    if let Some(legacy) = &config.legacy_config_path {
        let current = Config::platform_config_path()
            .expect("a legacy platform config path implies ProjectDirs resolved");
        tracing::warn!(
            legacy = %legacy.display(),
            current = %current.display(),
            "loaded configuration from a legacy path; axon-server init writes the current path and will not overwrite this file. Copy this file to the current path first (keep store_key), then move the data/cache directories"
        );
    } else if config.used_legacy_data_dirs {
        tracing::warn!(
            "using pre-rename data/cache directories because they exist on disk and the current axon-server paths do not; move the trees (or pin the paths) when convenient"
        );
    }
    if let Some(secs) = config.sync.ephemeral_send_timeout_secs {
        tracing::warn!(
            ephemeral_send_timeout_secs = secs,
            read_receipt_timeout_secs = config.sync.read_receipt_timeout_secs,
            typing_timeout_secs = config.sync.typing_timeout_secs,
            "sync.ephemeral_send_timeout_secs is deprecated and applies only where the new key is unset; set sync.read_receipt_timeout_secs and sync.typing_timeout_secs instead"
        );
    }

    match cli.command {
        #[cfg(feature = "dev-tools")]
        Some(Command::Db { action }) => db::run(action, &config).await,
        Some(Command::Token { action }) => token::run(action, &config).await,
        Some(Command::Search { action }) => search::run(action, &config),
        Some(Command::Utd { .. }) => unreachable!("utd runs before config load"),
        Some(Command::Oauth { action }) => oauth::run(action, &config).await,
        // Handled above, before config load.
        Some(Command::Init(_)) => unreachable!("init runs before config load"),
        None => serve(config).await,
    }
}

/// Run the long-lived HTTP/WebSocket server until a shutdown signal arrives.
async fn serve(config: Config) -> anyhow::Result<()> {
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        git_hash = env!("AXON_GIT_HASH"),
        profile = env!("AXON_PROFILE"),
        build_time = env!("AXON_BUILD_TIME"),
        rustc_version = env!("AXON_RUSTC_VERSION"),
        "axon starting"
    );
    log_fd_limit();

    // Fail fast (before any side effects) on an unsafe bind. Axon serves plain
    // HTTP and the /v1 API carries credentials (login passwords, recovery keys,
    // bearer tokens); the tech spec requires client↔Axon TLS. So a non-loopback
    // bind is refused unless the operator explicitly accepts cleartext on the
    // wire — the safe setup is loopback + a TLS-terminating reverse proxy.
    let addr = config.socket_addr();
    if !addr.ip().is_loopback() {
        anyhow::ensure!(
            config.server.allow_insecure_bind,
            "refusing to bind non-loopback address {addr} over plain HTTP: Axon serves \
             credentials in cleartext. Front it with a TLS-terminating reverse proxy and bind \
             loopback, or set server.allow_insecure_bind = true \
             (AXON_SERVER__ALLOW_INSECURE_BIND=true) to override on a trusted network.",
        );
        tracing::warn!(
            %addr,
            "binding a non-loopback address over plain HTTP (server.allow_insecure_bind set); \
             ensure a TLS reverse proxy or trusted private network fronts Axon"
        );
    }

    let store = Store::connect_with_config(&config.database)
        .await
        .context("connecting to database")?;
    let push = crate::push::load_push_material(&config.push)
        .await
        .context("loading push provider keys")?;
    let reaped = store
        .reap_push_registrations()
        .await
        .context("reaping push registrations")?;
    if reaped > 0 {
        tracing::info!(
            reaped,
            "removed push registrations whose sessions are not live"
        );
    }
    let bootstrap = maybe_offer_web_bootstrap(&store, &config).await?;

    // Open the search index and spawn its background indexing actor (M9), when
    // enabled. The actor owns the sole Tantivy writer. `open` reports whether the
    // physical index is `fresh` (new, empty, or built against a different schema
    // version); if so the actor seeds the corpus from the store as a background
    // task — boot never blocks on it, even for a large corpus. Either way it then
    // drains the durable `search_outbox` change log, indexing live events as they
    // arrive. We hand its producer handle to the sync engine. We also retain the
    // read side (`SearchIndex`) and adapt it onto the API's `SearchQuery` port so
    // `GET /v1/search` can query it (M9b); the actor's writer and our retained Arc
    // both keep the underlying index alive.
    let (index_handle, index_join, index_cancel, search_port) = if config.search.enabled {
        let (search_index, fresh) = axon_search::SearchIndex::open(&config.search.index_path)
            .context("opening search index")?;
        let search_index = Arc::new(search_index);
        let handles = search_index
            .spawn_indexer(store.clone(), fresh, indexer_options(&config.search))
            .context("starting search indexer")?;
        let search_port: Arc<dyn axon_api::SearchQuery> = Arc::new(search::SearchAdapter::new(
            search_index,
            config.search.max_concurrent_queries,
            std::time::Duration::from_millis(config.search.query_timeout_ms),
        ));
        (
            Some(handles.handle),
            Some(handles.join),
            Some(handles.cancel),
            Some(search_port),
        )
    } else {
        tracing::info!("search disabled (search.enabled = false); not indexing");
        (None, None, None, None)
    };

    // Open the bounded on-disk media cache (M11). Its handle is threaded into
    // the sync engine so account-deletion teardown can purge an account's cached
    // media (ADR 0024 step 5). Opening it rebuilds the LRU index from disk and
    // evicts down to the configured cap; failure is fatal since the media route
    // depends on it.
    let media_cache = axon_media::MediaCache::open(&config.media)
        .await
        .context("opening media cache")?;
    spawn_fd_diagnostics(media_cache.clone());

    // Start the sync engine: runs one supervised Simplified Sliding Sync task
    // per active account (accounts come into existence only via the runtime
    // login/import API — there is no boot-time provisioning, ADR 0024).
    let push_changed = std::sync::Arc::new(tokio::sync::Notify::new());
    let sync_engine = SyncEngine::start(
        store.clone(),
        config.sync.clone(),
        index_handle,
        media_cache.handle(),
        push.clone(),
        push_changed.clone(),
    )
    .await
    .context("starting sync engine")?;

    // The API shares the sync engine's live-event bus so `/v1/ws` can fan out
    // events as they're persisted, its message gateway (adapted onto the API's
    // MessageSender port) so the mutation routes can send via the SDK, its
    // lifecycle engine (adapted onto the AccountLifecycle port) so the login route
    // can add/reactivate accounts at runtime, and its verification engine (adapted
    // onto the VerificationService port) so the verify routes can drive SAS flows,
    // and its sender-trust engine (adapted onto the SenderTrustService port) so the
    // verification-bundle route can read per-event trust (M7c), and its
    // device-list engine (adapted onto the DeviceListService port) so a client
    // can list a user's devices before starting SAS verification (M16, ADR
    // 0060), and its cached member-profile engine so `/members` can enrich
    // missing avatar URLs without client-side fan-out. The bearer-token verifier
    // (M7b) is backed straight by the store.
    let sender = Arc::new(GatewayAdapter::new(
        sync_engine.gateway().with_original_uploads(
            axon_sync::OriginalUploads::new(&config.media)
                .context("building the media upload HTTP client")?,
        ),
        GatewayTimeouts {
            send_mutation: std::time::Duration::from_secs(config.sync.send_mutation_timeout_secs),
            upstream_upload: std::time::Duration::from_secs(
                config.media.upstream_upload_timeout_secs,
            ),
            read_receipt: std::time::Duration::from_secs(config.sync.read_receipt_timeout_secs),
            typing: std::time::Duration::from_secs(config.sync.typing_timeout_secs),
            membership_mutation: std::time::Duration::from_secs(
                config.sync.membership_mutation_timeout_secs,
            ),
            room_entry: std::time::Duration::from_secs(config.sync.room_entry_timeout_secs),
        },
    ));
    // Same adapter, unsized onto the ephemeral-outbound port (read receipts /
    // typing notices, ADR 0067 / ADR 0068 M19a) alongside `MessageSender` below.
    let ephemeral: Arc<dyn axon_api::EphemeralSender> = sender.clone();
    // Same adapter again, unsized onto the room-membership port (leave/forget/
    // invite/kick/ban/unban, ADR 0068 M19b).
    let membership: Arc<dyn axon_api::MembershipSender> = sender.clone();
    // Same adapter again, unsized onto the room-entry port (join/knock/
    // create_room/create_dm, ADR 0068 M19c).
    let room_entry: Arc<dyn axon_api::RoomEntrySender> = sender.clone();
    // Same adapter again, unsized onto the room-settings port (name/topic/
    // avatar/tags, ADR 0068 M19d).
    let room_settings: Arc<dyn axon_api::RoomSettingsSender> = sender.clone();
    let image_packs: Arc<dyn axon_api::ImagePackSender> = sender.clone();
    // Same adapter again, unsized onto the power-levels port (role
    // thresholds + per-user levels, ADR 0068 M19e).
    let power_levels: Arc<dyn axon_api::PowerLevelsSender> = sender.clone();
    // Same adapter again, unsized onto the notification-settings port (room
    // modes and account defaults, ADR 0145).
    let notification_settings: Arc<dyn axon_api::NotificationSettingsSender> = sender.clone();
    // Same adapter again, unsized onto the account-actions port (profile,
    // ignore list, directory search, ADR 0068 M19f).
    let account_actions: Arc<dyn axon_api::AccountActionsSender> = sender.clone();
    let matrix_oauth_acquire = Arc::new(MatrixOAuthAcquireAdapter(
        sync_engine.matrix_oauth_acquire(),
    ));
    // Browser sign-in is a third method of the same acquisition engine (ADR 0117).
    let matrix_oauth_browser = Arc::new(MatrixOAuthBrowserAdapter(
        sync_engine.matrix_oauth_acquire(),
    ));
    let matrix_oauth_grant = Arc::new(MatrixOAuthGrantAdapter(sync_engine.matrix_oauth_grant()));
    let verify = Arc::new(VerificationAdapter(sync_engine.verification()));
    let trust = Arc::new(TrustAdapter(sync_engine.sender_trust()));
    let devices = Arc::new(DeviceAdapter(sync_engine.devices()));
    let member_profiles = Arc::new(MemberProfileAdapter(sync_engine.member_profiles()));
    let verifier = Arc::new(axon_api::StoreTokenVerifier::new(store.clone()));
    let media = Arc::new(CachingMediaProxy::new(
        media_cache,
        sync_engine.media_fetcher(std::time::Duration::from_secs(
            config.media.fetch_timeout_secs,
        )),
    ));
    // The effective upload limit (ADR 0143 section 6): Axon's own cap and
    // each account's cached homeserver `m.upload.size`, the same for account
    // reads and staging.
    let upload_limits: Arc<dyn axon_api::UploadLimitProvider> =
        Arc::new(status::UploadLimitAdapter {
            limits: sync_engine.upload_limits(),
            local_max_bytes: config.media.max_upload_bytes,
        });
    let uploads = Arc::new(
        FilesystemStagedUploads::new(store.clone(), &config.media)
            .context("configuring staged media uploads")?
            .with_upload_limits(upload_limits.clone()),
    );
    // Asynchronous media sends first (ADR 0143 section 2): release abandoned
    // admissions and requeue or settle interrupted attempts before anything
    // else at boot reads the staged uploads their claims hold.
    let recovered_media_sends = axon_api::recover_media_sends(&store, &*uploads)
        .await
        .context("recovering asynchronous media sends")?;
    // M15c reconcile (ADR 0059, GH #286): resets crash-wedged `sending` rows,
    // prunes row-less staged-upload files, and sweeps already-expired staged
    // rows, all before any client traffic can race it. `spawn_expiry_sweeper`
    // then repeats the expiry sweep for the rest of the process's life.
    uploads.reconcile_boot().await;
    crate::uploads::spawn_expiry_sweeper(uploads.clone());
    crate::inline_media::spawn_backfill(store.clone());
    let backfill_status = Arc::new(status::BackfillStatusAdapter(sync_engine.backfill_health()));
    let sync_status = Arc::new(status::SyncStatusAdapter(sync_engine.sync_health()));
    let homeserver_status = Arc::new(status::HomeserverStatusAdapter(
        sync_engine.homeserver_gates(),
    ));
    let room_details = Arc::new(status::RoomDetailAcquisitionAdapter(
        sync_engine.room_detail_acquisitions(),
    ));
    let sync_state = Arc::new(status::SyncStateAdapter(sync_engine.sync_health()));
    let backup_state = Arc::new(status::BackupStateAdapter(sync_engine.backup_health()));

    // OAuth 2.0 authorization server (M14, ADR 0054), when enabled. Provider
    // construction is async (discovery-doc fetch), so it happens here rather
    // than inside `AppState`/`router` — a failure here is fatal at boot,
    // consistent with the search index / media cache above.
    let oauth = if config.oauth.enabled {
        let runtime = build_oauth_runtime(&config.oauth)
            .await
            .context("configuring oauth")?;
        axon_api::spawn_oauth_rate_limit_sweeper(runtime.clone());
        Some(runtime)
    } else {
        tracing::info!("oauth disabled (oauth.enabled = false); /v1/oauth/* will 404");
        None
    };

    let send_thumbnailer = Arc::new(image_send::ImageSendService::new(
        store.clone(),
        config.media.send_thumbnails,
    ));
    // Admission and the worker (ADR 0143): the worker runs an accepted send
    // only once its account's sync is ready, and as many at once as the
    // upstream upload pool allows.
    let media_sends = axon_api::MediaSends::start(
        recovered_media_sends,
        axon_api::MediaSendPorts {
            store: store.clone(),
            sender: sender.clone(),
            uploads: uploads.clone(),
            thumbnailer: Some(send_thumbnailer.clone()),
            live: sync_engine.live_events(),
            sync_state: sync_state.clone(),
        },
        config.media.max_concurrent_upstream_uploads,
    )
    .await
    .context("starting asynchronous media sends")?;
    // Logout stops the account's media sends at the dispatch boundary before
    // it closes their reconciliation (ADR 0143 section 2).
    let lifecycle = sync_engine
        .lifecycle()
        .with_media_sends(media_sends.clone());
    // An account whose homeserver ends its session is signed out through the
    // same port, so its media sends settle the same way (ADR 0154).
    sync_engine.sign_out_rejected_sessions(lifecycle.clone());
    let lifecycle = Arc::new(LifecycleAdapter(lifecycle));
    let mut state = axon_api::AppState::new(
        store,
        sync_engine.live_events(),
        sender,
        lifecycle,
        verify,
        trust,
        devices,
        verifier,
        media,
        search_port,
    )
    .with_backfill_status(backfill_status)
    .with_sync_status(sync_status)
    .with_homeserver_status(homeserver_status)
    .with_room_detail_acquisition(room_details)
    .with_sync_state(sync_state)
    .with_backup_state(backup_state)
    .with_upload_limits(upload_limits)
    .with_matrix_oauth_acquire(matrix_oauth_acquire)
    .with_matrix_oauth_browser(matrix_oauth_browser)
    .with_matrix_oauth_grant(matrix_oauth_grant)
    .with_build_info(axon_api::BuildInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        git_hash: env!("AXON_GIT_HASH").to_owned(),
        profile: env!("AXON_PROFILE").to_owned(),
        build_time: env!("AXON_BUILD_TIME").to_owned(),
        rustc_version: env!("AXON_RUSTC_VERSION").to_owned(),
    })
    .with_member_profiles(member_profiles)
    .with_room_identity(Arc::new(room_identity::RoomIdentityAdapter(
        sync_engine.room_identity(),
    )))
    // Matrix-link cards (ADR 0138): built once, so every read shares the
    // reader's process-wide cap.
    .with_linked_events(Arc::new(LinkedEventAdapter(sync_engine.linked_events())))
    .with_preview_generator(Arc::new(preview_generation::PreviewGenerationService::new(
        sync_engine
            .preview_generator()
            .context("configuring preview generation")?,
        uploads.clone(),
    )))
    .with_staged_uploads(uploads)
    .with_send_thumbnailer(send_thumbnailer)
    .with_media_sends(media_sends)
    .with_ephemeral(ephemeral)
    .with_membership(membership)
    .with_room_entry(room_entry)
    .with_room_settings(room_settings)
    .with_image_packs(image_packs)
    .with_power_levels(power_levels)
    .with_notification_settings(notification_settings)
    .with_account_actions(account_actions)
    .with_management(config.server.management_api)
    .with_web_client(config.server.web_client)
    .with_push(push)
    .with_push_changed(push_changed)
    // After `with_web_client`: it relocates the web client only when served.
    .with_base_path(config.server.base_path.clone())
    .context("serving under server.base_path")?;
    let base_path = &config.server.base_path;
    if !base_path.is_root() {
        tracing::info!(
            base_path = %base_path,
            "serving under base path {base_path}; requests without it are accepted too"
        );
        if config.oauth.enabled {
            if let Some(external) = config.oauth.external_base_url.as_deref() {
                if external_base_url_misses_base_path(external, base_path) {
                    tracing::warn!(
                        "oauth.external_base_url ({external}) does not end with server.base_path \
                         ({base_path}); if clients reach Axon under {base_path}, add it there, or \
                         sign-in providers will send their callbacks to a path that does not exist"
                    );
                }
            }
        }
    }
    if !config.server.management_api {
        tracing::info!(
            "management API disabled (server.management_api = false); \
             /v1/management/* answers 403"
        );
    }
    if web_client_served(&config) {
        tracing::info!("web client served at {}", browsable_url(addr, base_path));
        if !addr.ip().is_loopback() {
            tracing::warn!(
                "the web client shares the API's listener ({addr}), so it is reachable from \
                 other machines; set server.web_client = false to serve the API only"
            );
        }
    } else if axon_api::web_client_embedded() {
        tracing::info!("web client disabled (server.web_client = false); serving the API only");
    } else {
        tracing::info!("web client not built into this binary; serving the API only");
    }
    if let Some(oauth) = oauth {
        state = state.with_oauth(oauth);
    }
    if let Some(bootstrap) = bootstrap.clone() {
        state = state.with_bootstrap(bootstrap);
    }
    let app = axon_api::router(state);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;

    tracing::info!(%addr, "axon listening");
    if let Some(bootstrap) = &bootstrap {
        println!(
            "First-credential web bootstrap is armed: open {}{}",
            browsable_origin(addr),
            bootstrap.url_path()
        );
        if bootstrap.allow_remote {
            println!(
                "Remote bootstrap is enabled; ensure this address is protected by TLS, a proxy, or a trusted network."
            );
        } else {
            println!("Bootstrap requests from non-loopback peers will be rejected.");
        }
    }

    // `with_connect_info` gives the peer's `SocketAddr` to any handler/layer
    // that extracts `ConnectInfo<SocketAddr>` — the oauth rate limiter (M14,
    // ADR 0054) is the one consumer today.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server error")?;

    // HTTP has drained; now wind down the sync tasks and wait for them to flush
    // their SDK stores before exiting. This drops every `IndexHandle` the sync
    // engine held, closing the search actor's channel.
    tracing::info!("stopping sync engine");
    let (sync_drained, search_drained) = tokio::join!(
        sync_engine.shutdown(),
        shutdown_search_indexer(index_cancel, index_join),
    );
    if !sync_drained || !search_drained {
        anyhow::bail!(
            "shutdown completed with timed-out tasks: sync_drained={sync_drained}, \
             search_drained={search_drained}"
        );
    }

    Ok(())
}

async fn maybe_offer_web_bootstrap(
    store: &Store,
    config: &Config,
) -> anyhow::Result<Option<axon_api::BootstrapConfig>> {
    if !store
        .first_credential_bootstrap_available()
        .await
        .context("checking first-credential bootstrap state")?
    {
        return Ok(None);
    }

    if config.server.bootstrap_web_auto {
        // Headless / container path (ADR 0052): there is no TTY to answer the
        // prompt in a detached container, so an explicit opt-in arms the
        // bootstrap directly. The access code is still unguessable and the
        // loopback/allow_remote gate still applies.
        tracing::info!(
            "first-credential web bootstrap armed non-interactively (server.bootstrap_web_auto)"
        );
    } else {
        // Interactive path: offer it only on a TTY, and only if the operator agrees.
        if !std::io::stdin().is_terminal() {
            return Ok(None);
        }
        let allowed = init::prompt_yes_no(
            "No Matrix accounts or client credentials were found. Allow one first credential to be created through the web interface?",
            true,
        )?;
        if !allowed {
            tracing::info!("first-credential web bootstrap declined by operator");
            return Ok(None);
        }
    }

    tracing::info!(
        allow_remote = config.server.bootstrap_web_allow_remote,
        web_client_url_configured = config.server.web_client_url.is_some(),
        web_client_served = web_client_served(config),
        "first-credential web bootstrap armed"
    );
    Ok(Some(
        axon_api::BootstrapConfig::new(
            config.server.bootstrap_web_allow_remote,
            generate_bootstrap_access_code(),
            bootstrap_web_client_url(
                config.server.web_client_url.as_deref(),
                web_client_served(config),
                &config.server.base_path,
            ),
        )
        // So the URL printed at startup carries the base path too.
        .with_base_path(config.server.base_path.clone()),
    ))
}

/// An address a browser on this machine can open for the web client served
/// under `base_path` by a listener on `addr`. `0.0.0.0` and `::` mean "every
/// address" and are not ones to visit, so they become the loopback address of
/// the same family.
fn browsable_url(addr: std::net::SocketAddr, base_path: &axon_core::BasePath) -> String {
    format!("{}{}", browsable_origin(addr), base_path.href())
}

/// Whether `oauth.external_base_url` looks like it forgot the base path (ADR
/// 0144 section 6). It is not derived from `base_path`, because it also
/// carries the public scheme and host, but its path almost always ends with
/// the base, and a missing one shows up only as a sign-in callback that 404s.
fn external_base_url_misses_base_path(
    external_base_url: &str,
    base_path: &axon_core::BasePath,
) -> bool {
    if base_path.is_root() {
        return false;
    }
    let Ok(url) = url::Url::parse(external_base_url) else {
        return false;
    };
    // `base_path` begins with `/`, so this matches whole segments only.
    !url.path()
        .trim_end_matches('/')
        .ends_with(base_path.as_str())
}

/// [`browsable_url`] without the trailing slash, for a path to follow.
fn browsable_origin(addr: std::net::SocketAddr) -> String {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

/// Whether this process answers non-API paths with the embedded web client
/// (ADR 0116): built in, and not switched off.
fn web_client_served(config: &Config) -> bool {
    axon_api::WebClientConfig::new(config.server.web_client).served()
}

/// Where the bootstrap success page hands the new credential. An explicit
/// `server.web_client_url` wins. Without one, a process that serves the web
/// client itself is its own answer: its base path (`/`, or `/axon/` under ADR
/// 0144) is same-origin, so the page's "Open web client" button can sign the
/// browser in with nothing to paste.
fn bootstrap_web_client_url(
    configured: Option<&str>,
    web_client_served: bool,
    base_path: &axon_core::BasePath,
) -> Option<String> {
    configured
        .map(str::to_owned)
        .or_else(|| web_client_served.then(|| base_path.href()))
}

fn generate_bootstrap_access_code() -> String {
    let mut rng = rand::rng();
    (0..6)
        .map(|_| {
            BOOTSTRAP_CODE_ALPHABET[rng.random_range(0..BOOTSTRAP_CODE_ALPHABET.len())] as char
        })
        .collect()
}

async fn shutdown_search_indexer(
    index_cancel: Option<tokio_util::sync::CancellationToken>,
    index_join: Option<tokio::task::JoinHandle<()>>,
) -> bool {
    // The search actor normally exits once all IndexHandles are dropped (channel
    // close). However, the matrix-sdk keeps internal background tasks that hold an
    // Arc to the Client — and the PersistContext (with its IndexHandle) lives inside
    // that Arc — so the channel may never close. Cancel the actor directly to ensure
    // a prompt exit; the durable outbox self-heals any un-drained work on next boot.
    if let Some(cancel) = index_cancel {
        cancel.cancel();
    }
    let Some(join) = index_join else {
        return true;
    };

    tracing::info!("stopping search indexer");
    match tokio::time::timeout(SEARCH_SHUTDOWN_DRAIN_TIMEOUT, join).await {
        Ok(_) => true,
        Err(_) => {
            tracing::warn!(
                timeout_secs = SEARCH_SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "search indexer did not stop within the timeout; continuing shutdown"
            );
            false
        }
    }
}

/// Build the search indexer's tuning from config. The channel capacity and idle
/// poll cadence are fixed (not operator-facing); the batch size, seed throttle, and
/// writer heap come from `[search]`.
fn indexer_options(search: &axon_core::SearchConfig) -> axon_search::IndexerOptions {
    axon_search::IndexerOptions {
        // The channel only carries coalescing wakeup hints (the durable obligation
        // is the outbox), so a small bound is plenty; a full channel just drops a
        // redundant hint.
        channel_capacity: 64,
        // Drain at least this often even without a wakeup — the safety net against a
        // dropped hint, and the steady-state poll when notifications are quiet.
        idle_poll_interval: std::time::Duration::from_secs(2),
        writer_heap_mb: search.writer_heap_mb,
        batch_size: search.index_batch_size,
        seed_throttle: std::time::Duration::from_millis(search.build_throttle_ms),
    }
}

/// Build the OAuth runtime from `[oauth]` config: construct a
/// `GenericOidcProvider` (discovery-doc fetch) for each of Google/Microsoft
/// that has `enabled = true`, plus the credentialed Apple browser provider.
async fn build_oauth_runtime(
    oauth_config: &axon_core::OauthConfig,
) -> anyhow::Result<Arc<axon_api::OAuthRuntime>> {
    anyhow::ensure!(
        oauth_config
            .external_base_url
            .as_deref()
            .is_some_and(|url| !url.is_empty()),
        "oauth.external_base_url is required when oauth.enabled = true (it becomes the base of \
         every upstream provider's redirect_uri)"
    );

    let http = axon_api::oauth_http_client();
    let mut providers: std::collections::HashMap<&'static str, Arc<dyn axon_api::OidcProvider>> =
        std::collections::HashMap::new();

    let (apple, google, microsoft) = tokio::try_join!(
        async {
            if oauth_config.providers.apple.enabled {
                let provider = oauth::apple_provider_with_http(oauth_config, http.clone()).await?;
                Ok::<_, anyhow::Error>(Some(provider))
            } else {
                Ok(None)
            }
        },
        discover_generic_provider("google", &oauth_config.providers.google, &http),
        discover_generic_provider("microsoft", &oauth_config.providers.microsoft, &http),
    )?;
    let native_apple = if oauth_config.providers.apple.native_enabled {
        let audiences = oauth_config.providers.apple.native_audiences.clone();
        Some(Arc::new(match &apple {
            Some(provider) => provider.native_verifier(audiences)?,
            None => axon_api::AppleNativeVerifier::new(http, audiences)?,
        }) as Arc<dyn axon_api::NativeIdentityVerifier>)
    } else {
        None
    };
    for (name, provider) in [
        (
            "apple",
            apple.map(|provider| Arc::new(provider) as Arc<dyn axon_api::OidcProvider>),
        ),
        ("google", google),
        ("microsoft", microsoft),
    ] {
        if let Some(provider) = provider {
            providers.insert(name, provider);
        }
    }

    let mut runtime = axon_api::OAuthRuntime::new(oauth_config, providers);
    runtime.native_apple = native_apple;
    Ok(Arc::new(runtime))
}

/// Confirm `provider_name`'s config carries everything `GenericOidcProvider`
/// needs (assumes the caller already checked `config.enabled`) — shared
/// between server boot ([`discover_generic_provider`]) and `axon oauth
/// bind`'s own pre-flight check ([`crate::oauth::run`]), so the two can't
/// silently disagree about what "configured" means: without this, the CLI
/// could print a bind URL for a provider the running server never actually
/// registered because its `issuer`/`client_id`/`client_secret` were missing.
pub(crate) fn require_generic_provider_configured<'a>(
    provider_name: &str,
    config: &'a axon_core::GenericOauthProviderConfig,
) -> anyhow::Result<(&'a str, &'a str, &'a str)> {
    let issuer = config.issuer.as_deref().with_context(|| {
        format!("oauth.providers.{provider_name}.issuer is required when enabled")
    })?;
    let client_id = config.client_id.as_deref().with_context(|| {
        format!("oauth.providers.{provider_name}.client_id is required when enabled")
    })?;
    let client_secret = config.client_secret.as_deref().with_context(|| {
        format!("oauth.providers.{provider_name}.client_secret is required when enabled")
    })?;
    Ok((issuer, client_id, client_secret))
}

/// Fetch `provider_name`'s discovery document and build its
/// `GenericOidcProvider`, or `Ok(None)` if it isn't enabled. A missing
/// `issuer`/`client_id`/`client_secret` on an enabled provider is a clear
/// boot-time error rather than a confusing runtime 404 later.
async fn discover_generic_provider(
    provider_name: &'static str,
    config: &axon_core::GenericOauthProviderConfig,
    http: &reqwest::Client,
) -> anyhow::Result<Option<Arc<dyn axon_api::OidcProvider>>> {
    if !config.enabled {
        return Ok(None);
    }
    let (issuer, client_id, client_secret) =
        require_generic_provider_configured(provider_name, config)?;

    let provider = axon_api::GenericOidcProvider::discover(
        provider_name,
        http.clone(),
        issuer,
        client_id.to_owned(),
        client_secret.to_owned(),
    )
    .await
    .map_err(|err| anyhow::anyhow!("discovering {provider_name} OIDC configuration: {err}"))?;
    Ok(Some(Arc::new(provider) as Arc<dyn axon_api::OidcProvider>))
}

/// Log the process's `RLIMIT_NOFILE` (soft/hard) once at boot. Diagnostic only
/// (see the fd-exhaustion investigation, GH #242): this pins down, from the
/// very first log line, whether a future "Too many open files" crash is
/// hitting a low ceiling inherited from the launching environment (macOS's
/// launchd-wide soft default is 256) versus an actual leak past a generous
/// one.
fn log_fd_limit() {
    #[cfg(unix)]
    {
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `rlim` is a valid, correctly-sized out-param for `getrlimit`.
        let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
        if ret == 0 {
            tracing::info!(
                soft = %fmt_rlim(rlim.rlim_cur),
                hard = %fmt_rlim(rlim.rlim_max),
                "RLIMIT_NOFILE at boot",
            );
        } else {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "failed to read RLIMIT_NOFILE",
            );
        }
    }
    #[cfg(not(unix))]
    {
        tracing::debug!("RLIMIT_NOFILE is not applicable on this platform");
    }
}

#[cfg(unix)]
fn fmt_rlim(v: libc::rlim_t) -> String {
    if v == libc::RLIM_INFINITY {
        "unlimited".to_string()
    } else {
        v.to_string()
    }
}

/// Periodically log signals relevant to the fd-exhaustion investigation (GH
/// #242): the media cache's currently-open serve handles (the one place this
/// process deliberately holds a file open per in-flight request) alongside its
/// on-disk LRU size. If `open_handles` climbs and never comes back down across
/// several ticks, that isolates the leak to media serving rather than
/// matrix-rust-sdk or Tantivy. Runs for the life of the process — logging has
/// no state to drain, so it isn't wired into the shutdown sequence.
fn spawn_fd_diagnostics(media_cache: axon_media::MediaCache) {
    const INTERVAL: Duration = Duration::from_secs(300);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(INTERVAL);
        tick.tick().await; // first tick fires immediately; skip it, we just booted
        loop {
            tick.tick().await;
            let stats = media_cache.stats();
            tracing::info!(
                open_handles = stats.open_handles,
                cache_entries = stats.entries,
                cache_bytes = stats.total_bytes,
                "media cache fd diagnostics",
            );
        }
    });
}

/// Initialize the `tracing` subscriber. Honors `RUST_LOG` if set, otherwise
/// falls back to the configured log level.
fn init_tracing(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));

    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .init();
}

fn config_env_present() -> bool {
    std::env::var_os("DATABASE_URL").is_some()
        || std::env::vars_os().any(|(key, _)| {
            key.to_str()
                .is_some_and(|key| key.starts_with("AXON_") && key != "AXON_CONFIG")
        })
}

/// Whether the environment supplies the one setting with no default, the
/// database URL (`DATABASE_URL` or `AXON_DATABASE__URL`, in any case, as the
/// config loader reads them).
fn database_url_env_present() -> bool {
    database_url_among(std::env::vars_os().filter_map(|(key, _)| key.into_string().ok()))
}

fn database_url_among(keys: impl IntoIterator<Item = String>) -> bool {
    keys.into_iter().any(|key| {
        key.eq_ignore_ascii_case("DATABASE_URL") || key.eq_ignore_ascii_case("AXON_DATABASE__URL")
    })
}

/// Resolve when the process receives Ctrl-C or (on Unix) SIGTERM, so the server
/// drains in-flight requests before exiting — important under a container
/// orchestrator.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("shutdown signal received");
}

#[cfg(test)]
mod browsable_url_tests {
    use super::{browsable_origin, browsable_url, external_base_url_misses_base_path};
    use axon_core::BasePath;

    #[test]
    fn an_unspecified_bind_is_reported_as_loopback() {
        for (bound, url) in [
            ("127.0.0.1:8080", "http://127.0.0.1:8080/"),
            ("0.0.0.0:8080", "http://127.0.0.1:8080/"),
            ("[::]:8473", "http://[::1]:8473/"),
            ("192.0.2.7:8080", "http://192.0.2.7:8080/"),
        ] {
            assert_eq!(
                browsable_url(bound.parse().expect("address"), &BasePath::root()),
                url
            );
        }
    }

    #[test]
    fn the_bootstrap_handoff_defaults_to_the_base_path() {
        use super::bootstrap_web_client_url;
        let base = BasePath::parse("/axon").unwrap();
        assert_eq!(
            bootstrap_web_client_url(None, true, &base).as_deref(),
            Some("/axon/")
        );
        assert_eq!(
            bootstrap_web_client_url(None, true, &BasePath::root()).as_deref(),
            Some("/")
        );
        assert_eq!(bootstrap_web_client_url(None, false, &base), None);
        assert_eq!(
            bootstrap_web_client_url(Some("https://web.example/"), true, &base).as_deref(),
            Some("https://web.example/"),
            "an explicit URL wins"
        );
    }

    #[test]
    fn the_web_client_url_carries_the_base_path() {
        let base = BasePath::parse("/axon").unwrap();
        assert_eq!(
            browsable_url("0.0.0.0:8080".parse().unwrap(), &base),
            "http://127.0.0.1:8080/axon/"
        );
    }

    #[test]
    fn an_external_base_url_without_the_base_path_is_flagged() {
        let base = BasePath::parse("/axon").unwrap();
        for external in [
            "https://example.com/axon",
            "https://example.com/axon/",
            "https://example.com/apps/axon/",
        ] {
            assert!(
                !external_base_url_misses_base_path(external, &base),
                "{external}"
            );
        }
        for external in [
            "https://example.com",
            "https://example.com/",
            "https://example.com/xaxon/",
            "https://example.com/axon/v1",
        ] {
            assert!(
                external_base_url_misses_base_path(external, &base),
                "{external}"
            );
        }
        assert!(!external_base_url_misses_base_path(
            "https://example.com",
            &BasePath::root()
        ));
    }

    #[test]
    fn the_origin_takes_a_path_without_a_doubled_slash() {
        let origin = browsable_origin("0.0.0.0:8473".parse().expect("address"));
        assert_eq!(
            format!("{origin}/bootstrap/abc"),
            "http://127.0.0.1:8473/bootstrap/abc"
        );
    }
}

#[cfg(test)]
mod database_url_env_tests {
    use super::database_url_among;

    fn among(keys: &[&str]) -> bool {
        database_url_among(keys.iter().map(|key| (*key).to_owned()))
    }

    #[test]
    fn only_a_database_url_counts() {
        assert!(among(&["DATABASE_URL"]));
        assert!(among(&["AXON_DATABASE__URL"]));
        assert!(among(&["axon_database__url"]));
        // A client's variable, or a server setting that is not the database,
        // leaves the process without one.
        assert!(!among(&["AXON_BASE_URL", "AXON_SERVER__PORT", "HOME"]));
        assert!(!among(&[]));
    }
}

#[cfg(test)]
mod oauth_runtime_tests {
    use super::*;

    #[tokio::test]
    async fn native_only_needs_audiences_but_no_apple_private_credentials() {
        let mut config = axon_core::OauthConfig {
            external_base_url: Some("https://axon.example".into()),
            ..Default::default()
        };
        config.providers.apple.native_enabled = true;
        assert!(build_oauth_runtime(&config).await.is_err());
        config.providers.apple.native_audiences = vec!["org.matrixaxon.axon".into()];
        let runtime = build_oauth_runtime(&config).await.unwrap();
        assert!(runtime.native_apple.is_some());
        assert!(runtime.providers.is_empty());
        config.providers.apple.native_enabled = false;
        let runtime = build_oauth_runtime(&config).await.unwrap();
        assert!(runtime.native_apple.is_none());
    }

    #[tokio::test]
    async fn providers_initialize_concurrently_and_disabled_providers_are_skipped() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let app = axum::Router::new().route(
            "/{provider}/.well-known/openid-configuration",
            axum::routing::get({
                let base = base.clone();
                move || {
                    let barrier = barrier.clone();
                    let base = base.clone();
                    async move {
                        // Neither discovery may finish until both have started.
                        barrier.wait().await;
                        axum::Json(serde_json::json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"),
                            "jwks_uri": format!("{base}/keys")
                        }))
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = axon_core::OauthConfig {
            external_base_url: Some("https://axon.example".into()),
            ..Default::default()
        };
        config.providers.google = axon_core::GenericOauthProviderConfig {
            enabled: true,
            issuer: Some(format!("{base}/google")),
            client_id: Some("test-client".into()),
            client_secret: Some(axon_core::generate_opaque_secret()),
        };
        config.providers.microsoft = config.providers.google.clone();
        config.providers.microsoft.issuer = Some(format!("{base}/microsoft"));
        config.providers.apple = axon_core::AppleOauthConfig {
            enabled: true,
            client_id: Some("com.example.web".into()),
            team_id: Some("TEAM123456".into()),
            key_id: Some(axon_test_support::TEST_KID.into()),
            private_key: Some(axon_test_support::ec_key().pem.clone()),
            ..Default::default()
        };
        let result =
            tokio::time::timeout(Duration::from_secs(5), build_oauth_runtime(&config)).await;
        server.abort();
        let _ = server.await;
        let runtime = result.expect("discovery was serialized").unwrap();
        assert_eq!(runtime.providers.len(), 3);
        for provider in runtime.providers.values().filter(|p| p.name() != "apple") {
            assert!(provider.is_cancellation("access_denied"));
            assert!(!provider.is_cancellation("user_cancelled_authorize"));
        }

        config.providers.google.enabled = false;
        config.providers.microsoft.enabled = false;
        config.providers.apple.enabled = false;
        // Discovery listener is gone; disabled providers must not contact it.
        assert!(build_oauth_runtime(&config)
            .await
            .unwrap()
            .providers
            .is_empty());
    }
}
