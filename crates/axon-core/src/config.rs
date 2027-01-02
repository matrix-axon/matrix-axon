//! Typed configuration loader.
//!
//! Configuration is layered, lowest precedence first:
//!
//! 1. Struct defaults (`#[serde(default)]`) — everything except `database.url`.
//! 2. A TOML file, if one is found (see [`Config::load_default`]).
//! 3. The bare `DATABASE_URL` environment variable, mapped onto `database.url`
//!    (so the project's existing `.env` / sqlx tooling works unchanged).
//! 4. `AXON_`-prefixed environment variables, nested with `__`
//!    (e.g. `AXON_SERVER__PORT=9090` sets `server.port`).
//!
//! Later layers override earlier ones.
//!
//! ## On-disk locations
//!
//! The durable SDK store ([`SyncConfig::data_dir`]) and search index
//! ([`SearchConfig::index_path`]) default under the platform **data** directory,
//! the media-upload staging area ([`MediaConfig::uploads_dir`]) under the
//! platform **data** directory, the disposable media cache
//! ([`MediaConfig::cache_dir`]) under the platform **cache** directory, and the
//! config file is discovered from the platform
//! **config** directory (see [`Config::discover_config_path`]). These follow OS
//! conventions — XDG on Linux, `~/Library` on macOS, Known Folders on Windows —
//! via the `directories` crate (ADR 0050). The project directory is `axon-server`
//! (the binary name), matching `axon-tui`. A pre-rename `axon` layout is still
//! *read* so an upgrade does not look at an empty new data dir. Any location can
//! be overridden by its config key or the matching `AXON_*` env var. When no
//! home directory is discoverable (e.g. a stripped-environment container), each
//! falls back to a CWD-relative `axon-data/…` path.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use figment::{
    providers::{Env, Format, Toml},
    Figment,
};
use serde::Deserialize;

use crate::base_path::BasePath;
use crate::error::ConfigError;

/// Top-level Axon configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// HTTP server bind settings.
    #[serde(default)]
    pub server: ServerConfig,
    /// Postgres connection settings. `database.url` is required.
    pub database: DatabaseConfig,
    /// Logging settings.
    #[serde(default)]
    pub log: LogConfig,
    /// Sync-engine settings: where the matrix-rust-sdk stores live and the
    /// key that encrypts each account's session at rest. Accounts themselves
    /// are added at runtime (`POST /v1/accounts/login` / `/import`), not
    /// provisioned from config.
    #[serde(default)]
    pub sync: SyncConfig,
    /// Full-text search settings: whether the Tantivy index is enabled and
    /// where it lives.
    #[serde(default)]
    pub search: SearchConfig,
    /// Media-proxy cache settings: whether the bounded on-disk LRU cache is
    /// enabled, where it lives, and its size bounds.
    #[serde(default)]
    pub media: MediaConfig,
    /// OAuth 2.0 authorization-server settings: whether axon issues its own
    /// bearer tokens via Apple/Google/Microsoft sign-in (M14, ADR 0054).
    #[serde(default)]
    pub oauth: OauthConfig,
    /// Remote-push provider keys (ADR 0113). Absent, or with every field
    /// empty, means that provider is not configured. Delivery is separate.
    #[serde(default)]
    pub push: crate::push::PushConfig,
    /// Set when the loaded file was the pre-rename platform path
    /// (`~/.config/axon/axon.toml` and the macOS/Windows equivalents). Not
    /// serialized; the server logs a warning once tracing is up. `None` for a
    /// current-path file, a CWD `./axon.toml`, an explicit `--config` that is
    /// not the legacy path, or env-only loads.
    #[serde(skip)]
    pub legacy_config_path: Option<PathBuf>,
    /// True when at least one omitted dir key was remapped because the
    /// pre-rename path exists on disk and the current `axon-server` path does
    /// not. Independent of [`Self::legacy_config_path`]: an env-only boot has
    /// no config file but can still have leftover `~/.local/share/axon/…`
    /// state. Not serialized; the server logs a warning once tracing is up.
    #[serde(skip)]
    pub used_legacy_data_dirs: bool,
}

/// HTTP server bind settings.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Address to bind. Defaults to `127.0.0.1` (loopback, safe by default;
    /// put a reverse proxy in front for external access).
    #[serde(default = "default_host")]
    pub host: IpAddr,
    /// Port to bind. Defaults to `8080`.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Permit binding a non-loopback address while Axon serves plain HTTP.
    ///
    /// Axon terminates no TLS itself, and the `/v1/` API carries credentials
    /// (login passwords, recovery keys, bearer tokens). The tech spec requires
    /// client↔Axon TLS, so the safe deployment is to bind loopback and front
    /// Axon with a TLS-terminating reverse proxy (or a private mesh VPN). The
    /// server therefore **refuses** a non-loopback bind unless this is set —
    /// an explicit, auditable "I accept cleartext on the wire" override for
    /// trusted-network or testing scenarios. Defaults to `false`.
    #[serde(default)]
    pub allow_insecure_bind: bool,
    /// Permit the one-time first-credential web bootstrap from non-loopback
    /// peers. Defaults to `false`, so an armed bootstrap is reachable only from
    /// localhost unless the operator explicitly opts into remote setup.
    ///
    /// The bootstrap surface's six-wrong-URL lockout counter is process-local
    /// and shared by every caller, not per-peer — enabling this turns that
    /// counter into a remotely triggerable denial of service against the
    /// operator's own setup flow (six bad requests from anywhere permanently
    /// close bootstrap for the rest of the process). Only set this behind
    /// TLS, a proxy, or a trusted network, same as any other non-loopback
    /// exposure.
    #[serde(default)]
    pub bootstrap_web_allow_remote: bool,
    /// Optional URL for the human-facing web client. When set, the one-time
    /// bootstrap success pages link there after showing the freshly minted
    /// credential. This is deliberately separate from `oauth.external_base_url`,
    /// which names the Axon API's public callback base.
    #[serde(default)]
    pub web_client_url: Option<String>,
    /// Arm the one-time first-credential web bootstrap **non-interactively**,
    /// for headless / container deployments. Normally the bootstrap is offered
    /// only on an interactive TTY (the operator answers a yes/no prompt); in a
    /// detached container there is no TTY, so it would never arm. When this is
    /// true and no credential yet exists, the server arms the bootstrap at
    /// startup without prompting and logs its URL. Defaults to `false`,
    /// preserving the interactive behavior. The loopback / `allow_remote`
    /// gate still applies — behind a reverse proxy every peer looks remote, so
    /// a proxied deployment also needs `bootstrap_web_allow_remote = true`.
    #[serde(default)]
    pub bootstrap_web_auto: bool,
    /// Serve the management API under `/v1/management/` (ADR 0109): the routes
    /// that let a client administer this instance — list and unbind sign-in
    /// identities today, with tokens and index maintenance to follow —
    /// without a shell on the server. Defaults to `true`.
    ///
    /// Set `false` to keep that power behind the command line. Every
    /// management route then answers `403 management_disabled`, and
    /// `GET /v1/status` reports it so clients hide the UI. The `axon-server`
    /// subcommands are unaffected either way.
    #[serde(default = "default_management_api")]
    pub management_api: bool,
    /// Serve the web client from this process (ADR 0116), at every path that
    /// is not the API. Defaults to `true`.
    ///
    /// It only has an effect in a binary built with the web client inside it
    /// (the `embed-web` feature and a built bundle, which release builds have); any other
    /// build has nothing to serve. The web client shares the API's listener,
    /// so it is reachable exactly where the API is: loopback only, unless
    /// `host` says otherwise. Set `false` to serve the API alone.
    #[serde(default = "default_web_client")]
    pub web_client: bool,
    /// The path at which clients reach this server (ADR 0144): `/axon` for
    /// `https://example.com/axon/`. Defaults to `/`.
    ///
    /// It names the whole server, API included, so a web client at `/axon/`
    /// finds the API at `/axon/v1/`. Requests are accepted with and without
    /// the prefix, so it works behind a proxy that strips the prefix and one
    /// that passes it through, and `/healthz` still answers at the root.
    /// Validated and normalised at load (see [`BasePath::parse`]); the first
    /// segment must not be one the server answers at the root (`v1`,
    /// `healthz`, `bootstrap`, the web client's files), which the server
    /// checks at startup.
    #[serde(default)]
    pub base_path: BasePath,
}

/// Postgres connection settings.
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Postgres connection URL, e.g. `postgres://axon:axon@localhost:5432/axon`.
    /// Required — supplied via `DATABASE_URL`, `AXON_DATABASE__URL`, or the
    /// `[database].url` key in the TOML file.
    pub url: String,
    /// Maximum size of the ordinary connection pool. Defaults to `5`.
    /// Hot reads have another pool of this size; status, indexing, and maintenance
    /// each reserve one additional connection.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// Finite SQL and pool deadlines, including slower bulk work.
    #[serde(default)]
    pub timeouts: DatabaseTimeouts,
}

/// PostgreSQL deadlines in seconds. Zero never disables a deadline.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DatabaseTimeouts {
    /// Ordinary statements, including status and authentication. Default: 10.
    pub statement_secs: u32,
    /// Runtime lock waits. Migrations use their longer statement budget. Default: 3.
    pub lock_secs: u32,
    /// Waiting for a pool connection, including connecting. Default: 5.
    pub acquire_secs: u32,
    /// Bulk statements on the separate single-connection pool. Default: 120.
    pub maintenance_statement_secs: u32,
    /// Startup migrations and developer database repair. Default: 600.
    pub migration_statement_secs: u32,
    /// Idle sessions inside a transaction, including abandoned locks. Default: 30.
    pub idle_transaction_secs: u32,
}

impl Default for DatabaseTimeouts {
    fn default() -> Self {
        Self {
            statement_secs: 10,
            lock_secs: 3,
            acquire_secs: 5,
            maintenance_statement_secs: 120,
            migration_statement_secs: 600,
            idle_transaction_secs: 30,
        }
    }
}

impl DatabaseConfig {
    /// Validate before opening any connections, including for direct store users.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.max_connections == 0 {
            return Err(ConfigError::Validation(
                "database.max_connections must be positive".into(),
            ));
        }
        for (name, seconds) in [
            ("statement_secs", self.timeouts.statement_secs),
            ("lock_secs", self.timeouts.lock_secs),
            ("acquire_secs", self.timeouts.acquire_secs),
            (
                "maintenance_statement_secs",
                self.timeouts.maintenance_statement_secs,
            ),
            (
                "migration_statement_secs",
                self.timeouts.migration_statement_secs,
            ),
            ("idle_transaction_secs", self.timeouts.idle_transaction_secs),
        ] {
            if !(1..=86_400).contains(&seconds) {
                return Err(ConfigError::Validation(format!(
                    "database.timeouts.{name} must be between 1 and 86400 seconds"
                )));
            }
        }
        if self.timeouts.maintenance_statement_secs < self.timeouts.statement_secs
            || self.timeouts.migration_statement_secs < self.timeouts.maintenance_statement_secs
        {
            return Err(ConfigError::Validation(
                "database statement deadlines must satisfy statement_secs <= maintenance_statement_secs <= migration_statement_secs".into(),
            ));
        }
        Ok(())
    }
}

/// Logging settings.
#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    /// `tracing` filter directive, e.g. `info` or `axon=debug,sqlx=warn`.
    /// Overridden by the `RUST_LOG` environment variable when set.
    #[serde(default = "default_log_level")]
    pub level: String,
}

/// Sync-engine settings.
#[derive(Debug, Clone, Deserialize)]
pub struct SyncConfig {
    /// Directory under which the matrix-rust-sdk state + crypto stores live,
    /// one subdirectory per account. Must be durable — losing it forces a
    /// re-login and the loss of historical Megolm sessions.
    #[serde(default = "default_sync_data_dir")]
    pub data_dir: PathBuf,
    /// Symmetric key used to encrypt the access token at rest (pgcrypto
    /// `pgp_sym_encrypt`) and to passphrase the SDK's SQLite store. Required
    /// once any account exists (via runtime login/import); the sync layer
    /// surfaces a readable error if it's missing when needed.
    #[serde(default)]
    pub store_key: Option<String>,
    /// Matrix OAuth client-registration policy used by QR login (ADR 0097).
    /// This is distinct from top-level [`OauthConfig`], where Axon acts as an
    /// authorization server for its own `/v1/` clients.
    #[serde(default)]
    pub matrix_oauth: MatrixOAuthConfig,
    /// Per-room timeline window the sliding-sync list requests (`n`). The SDK
    /// default is `1` (latest event only); we raise it so each room archives its
    /// last N events, giving the timeline read real depth to paginate. Since M10
    /// this is only a cold-start latency knob — the shallow window a room shows
    /// the instant it syncs — not the history bound: the backfill engine extends
    /// each room back toward its start in the background (ADR 0015, ADR 0043).
    /// A busier room than this between two responses leaves a hole that the
    /// backfill task fills (ADR 0140). Must be at least 1. Defaults to 20.
    #[serde(default = "default_timeline_limit")]
    pub timeline_limit: u32,
    /// Capacity of the live-event broadcast bus that feeds the `/v1/ws`
    /// WebSocket: the number of recent events the bus retains for a connected
    /// client before, if that client can't keep up, the oldest are dropped and
    /// it is told it lagged. Larger values tolerate slower/burstier clients at
    /// the cost of a bigger in-memory ring buffer; it never back-pressures sync.
    /// Defaults to 1024.
    #[serde(default = "default_live_event_buffer")]
    pub live_event_buffer: usize,
    /// Allowlist of *room-scoped* ephemeral event types (`m.typing`,
    /// `m.receipt`, …) forwarded verbatim onto the live-event bus as
    /// `LiveFrame::Ephemeral` (ADR 0056). An event type not on this list is
    /// dropped (logged at debug level) — the allowlist fails closed, so a
    /// future EDU type Axon hasn't reasoned about isn't forwarded by
    /// accident. An empty list disables ephemeral forwarding entirely.
    /// Defaults to `["m.typing", "m.receipt"]`.
    ///
    /// `m.presence` is deliberately absent from the default, and adding it
    /// here is **not sufficient** to enable it: presence is account-scoped,
    /// not room-scoped, and dispatches through a structurally different
    /// sync-engine handler this allowlist doesn't reach — forwarding it needs
    /// a second handler registration (real code), not just this config
    /// change, on top of settling the lag-domain question (see the ADR).
    /// `axon-sync` logs a warning at boot if `m.presence` is listed here
    /// anyway, since it would otherwise silently never be forwarded.
    #[serde(default = "default_ephemeral_event_types")]
    pub ephemeral_event_types: Vec<String>,
    /// Per-call timeout for an outbound message-like mutation — `send`, `edit`,
    /// `redact`, `react` (ADR 0030, issue #241) — in seconds. Defense-in-depth
    /// against a slow `SyncService`: even with the client-side `sync_state`
    /// guard (ADR 0030 decision #3), a caller that doesn't implement it (a
    /// bare `curl`, a future third-party client) could otherwise block inside
    /// `room.send()` for as long as the SDK's own megolm-session-import wait
    /// takes on a fresh device with a large key-backup import (ADR 0026),
    /// which can exceed a minute. A timeout here surfaces as a `504` instead
    /// of an indefinitely hung connection. Kept shorter than the TUI's own
    /// 60 s client-side timeout so the server always answers first. Also
    /// bounds a media send's event, after its upload (ADR 0142 section 8).
    /// Defaults to 30.
    #[serde(default = "default_send_mutation_timeout_secs")]
    pub send_mutation_timeout_secs: u64,
    /// Per-call timeout for an outbound read receipt (ADR 0067), in seconds.
    /// A receipt is durable state, and one that times out leaves the room's
    /// unread badge where it was, so it gets far longer than a typing notice
    /// (issue #627). Nothing waits on it, but the request stays open that
    /// long, so a reverse proxy in front of Axon needs a read timeout at least
    /// this long. Defaults to 30.
    #[serde(default = "default_read_receipt_timeout_secs")]
    pub read_receipt_timeout_secs: u64,
    /// Per-call timeout for an outbound typing notice (ADR 0068, M19a), in
    /// seconds. A notice expires on its own, so a late one is worthless.
    /// Defaults to 10.
    #[serde(default = "default_typing_timeout_secs")]
    pub typing_timeout_secs: u64,
    /// Deprecated: the one timeout read receipts and typing notices shared
    /// before issue #627. When set, it applies to whichever of
    /// `read_receipt_timeout_secs` and `typing_timeout_secs` the config
    /// omits, and `axon-server` logs a warning at boot.
    #[serde(default)]
    pub ephemeral_send_timeout_secs: Option<u64>,
    /// Per-call timeout for an outbound room-membership mutation — `invite`,
    /// `kick`, `ban`, `unban` (ADR 0068, M19b) — or an
    /// outbound room-settings mutation — `set_name`, `set_topic`,
    /// `remove_avatar`, `set_tag`, `remove_tag` (ADR 0068, M19d),
    /// `set_direct` (ADR 0103) — in
    /// seconds. Both groups share this one timeout: each is a purely
    /// local-room state or account-data write with no federation resolution
    /// involved, so there's no principled reason to tune them separately.
    /// Bounds a hung homeserver response so the request-handling task can't
    /// block on it unbounded (AGENTS.md's "every outbound call gets one"
    /// boundary-robustness rule). Defaults to 15. (Avatar-set is the one
    /// M19d verb that does a real media upload, so it reuses
    /// `media.upstream_upload_timeout_secs` instead of this value — see
    /// `axon-server`'s `GatewayAdapter`.)
    #[serde(default = "default_membership_mutation_timeout_secs")]
    pub membership_mutation_timeout_secs: u64,
    /// Per-call timeout for an outbound room-entry mutation — `join`,
    /// `knock`, `create_room`, `create_dm` (ADR 0068, M19c) — and for `leave`
    /// and `forget`, in seconds. Longer than
    /// `membership_mutation_timeout_secs` because these can involve
    /// federation resolution (an alias/`server_names` join) rather than a
    /// purely local-room state write, and leaving a large room needs state
    /// resolution (ADR 0121 decision 5). Defaults to 30.
    #[serde(default = "default_room_entry_timeout_secs")]
    pub room_entry_timeout_secs: u64,
    /// Enable the M10 history-backfill engine: a continuous, throttled background
    /// task that pages each joined room's pre-existing history backward through
    /// the same ingestion path as live sync (ADR 0043). When `false`, the task
    /// still runs, but only fills the holes that limited syncs leave (ADR 0140).
    /// Defaults to `true`.
    #[serde(default = "default_backfill_enabled")]
    pub backfill_enabled: bool,
    /// Run the one-time pass that re-reads each joined room's stored history
    /// against the homeserver and stores what is missing, to repair the holes
    /// limited syncs left before they were recorded (ADR 0140 decision 4). It
    /// runs inside the backfill task once after the upgrade, alternating with
    /// ordinary backfill, whatever `backfill_enabled` says. `false` is for an
    /// operator who must avoid that one-off load on the homeserver. Defaults
    /// to `true`.
    #[serde(default = "default_history_verify_enabled")]
    pub history_verify_enabled: bool,
    /// When `true`, the boot-time UTD re-decryption sweep retries every pending
    /// UTD on every process start. The default (`false`) attempts each row once
    /// at startup, then relies on the room-key arrival stream or an explicit
    /// manual retry to back-fill it later.
    #[serde(default)]
    pub always_redecrypt_utds_on_startup: bool,
    /// Events requested per `/messages` page during backfill. Larger pages
    /// backfill faster but hold the connection longer per request. Defaults to 100.
    #[serde(default = "default_backfill_page_size")]
    pub backfill_page_size: u32,
    /// Per-room bound on how many events backfill pulls before stopping (without
    /// marking the room complete, so raising the cap later resumes it). `0` means
    /// "to room start" — unbounded — which is safe because backfill is continuous
    /// and throttled. Defaults to 0.
    #[serde(default)]
    pub backfill_target_depth: u64,
    /// Delay between backfill pages, in milliseconds — the throttle that keeps
    /// backfill from starving live sync. Defaults to 1000.
    #[serde(default = "default_backfill_throttle_ms")]
    pub backfill_throttle_ms: u64,
    /// Per-request timeout for a backfill `/messages` page, in seconds. Bounds a
    /// hung homeserver request so it can't stall account teardown / server
    /// shutdown (the drain awaits the backfill task). Defaults to 30.
    #[serde(default = "default_backfill_page_timeout_secs")]
    pub backfill_page_timeout_secs: u64,
    /// When every joined room is complete or capped, how long backfill idles
    /// before re-polling the room list, in seconds. This is how a newly joined or
    /// re-joined room is picked up without a restart. Defaults to 45.
    #[serde(default = "default_backfill_idle_poll_secs")]
    pub backfill_idle_poll_secs: u64,
    /// Filesystem the backfill disk-space valve watches (via `statvfs`). Defaults
    /// to the sync `data_dir`. **Backfill's primary growth is the Postgres
    /// `events` table**, whose free space axon cannot measure when Postgres is on
    /// another host or a separate volume — point this at the filesystem holding
    /// the Postgres data directory (or the search index) when it differs from
    /// `data_dir`, or monitor that disk separately. On the common single-host /
    /// single-volume deploy the default already reflects Postgres's free space.
    #[serde(default)]
    pub backfill_disk_guard_path: Option<PathBuf>,
    /// Backfill pauses while free space on the guarded filesystem
    /// (`backfill_disk_guard_path`) is below this many bytes — a safety valve so
    /// unbounded backfill can't fill the disk. Live sync is unaffected. Defaults
    /// to 2 GiB.
    #[serde(default = "default_backfill_min_free_bytes")]
    pub backfill_min_free_bytes: u64,
    /// Backfill also pauses when free space is below this percentage of the
    /// filesystem (checked alongside `backfill_min_free_bytes`; either triggers a
    /// pause). Defaults to 5.0.
    #[serde(default = "default_backfill_min_free_percent")]
    pub backfill_min_free_percent: f64,
    /// When `true`, leaving (or being banned from) a room destructively purges its
    /// stored events, state, and search documents (ADR 0044). When `false` (the
    /// default), left rooms are retained but hidden from search by the membership
    /// filter; re-joining restores them.
    #[serde(default)]
    pub purge_on_leave: bool,
}

/// Matrix authorization-server registration settings (ADR 0097).
#[derive(Debug, Clone, Deserialize)]
pub struct MatrixOAuthConfig {
    /// Total budget for each request Axon itself sends to the authorization
    /// server: discovery, dynamic registration, and browser sign-in's device
    /// authorization and token-poll requests (ADR 0117). Defaults to 15
    /// seconds.
    #[serde(default = "default_matrix_oauth_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Public client IDs provisioned out-of-band for servers that do not allow
    /// dynamic client registration. Map keys are operator-chosen labels; each
    /// value names a homeserver or issuer URL.
    #[serde(default)]
    pub static_registrations: BTreeMap<String, MatrixOAuthStaticRegistration>,
}

/// One operator-provided public Matrix OAuth client registration.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MatrixOAuthStaticRegistration {
    /// Canonical homeserver or authorization-server issuer URL.
    pub server_url: String,
    /// Public OAuth client identifier. Client secrets are unsupported.
    pub client_id: String,
}

fn default_matrix_oauth_request_timeout_secs() -> u64 {
    15
}

impl Default for MatrixOAuthConfig {
    fn default() -> Self {
        Self {
            request_timeout_secs: default_matrix_oauth_request_timeout_secs(),
            static_registrations: BTreeMap::new(),
        }
    }
}

/// Full-text search (Tantivy) settings.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchConfig {
    /// Whether the search index is built and served. When `false`, the search
    /// indexer and the `GET /v1/search` query surface are disabled (the endpoint
    /// returns `503`); store writes still append `search_outbox` obligations, so
    /// re-enabling search catches up the work it missed. Defaults to `true`.
    #[serde(default = "default_search_enabled")]
    pub enabled: bool,
    /// Directory holding the Tantivy index. Must be durable; lives on the same
    /// disk as Postgres and inherits the operator's filesystem-level encryption
    /// (the index holds decrypted message text — see the tech spec). Defaults to
    /// the platform data directory's `axon-server/search`.
    #[serde(default = "default_search_index_path")]
    pub index_path: PathBuf,
    /// Rows streamed per batch by the indexer — both the corpus seed and the
    /// outbox drain. Bounds the indexer's working set and its share of the
    /// Postgres connection pool. Defaults to 1000.
    #[serde(default = "default_search_index_batch_size")]
    pub index_batch_size: i64,
    /// Delay between corpus-seed batches, in milliseconds. A throttle so a large
    /// from-scratch seed never starves live sync or API reads. Defaults to 0 (no
    /// delay).
    #[serde(default)]
    pub build_throttle_ms: u64,
    /// Heap budget for the single Tantivy `IndexWriter`, in megabytes. Bounds the
    /// indexer's memory. Defaults to 50.
    #[serde(default = "default_search_writer_heap_mb")]
    pub writer_heap_mb: usize,
    /// Maximum number of `GET /v1/search` queries executed concurrently. Each
    /// query runs on a blocking thread and keeps a Tantivy reader busy, so this
    /// caps how much of the blocking pool authenticated searches can occupy;
    /// requests over the limit queue rather than being rejected. Defaults to 8.
    #[serde(default = "default_search_max_concurrent_queries")]
    pub max_concurrent_queries: usize,
    /// Per-query wall-clock budget for `GET /v1/search`, in milliseconds. A query
    /// exceeding it returns `503` (the offset cap already bounds per-query work;
    /// this is a latency backstop). Defaults to 10000 (10s).
    #[serde(default = "default_search_query_timeout_ms")]
    pub query_timeout_ms: u64,
}

/// Media-proxy cache settings.
///
/// The media proxy (`GET /v1/media/…`) downloads and decrypts MXC content
/// through the account's homeserver connection and caches the plaintext bytes
/// in a bounded LRU cache on local disk. The homeserver is the source of truth;
/// this cache is a bounded convenience, never durable storage (there is
/// deliberately no S3 backend — see the implementation spec).
#[derive(Debug, Clone, Deserialize)]
pub struct MediaConfig {
    /// Whether the on-disk cache is used. When `false`, media is still proxied
    /// and served (each request fetches from the homeserver into a short-lived
    /// temporary file, serves it — with range support — then deletes it), but
    /// nothing is retained across requests. Defaults to `true`.
    #[serde(default = "default_media_enabled")]
    pub enabled: bool,
    /// Directory holding the media cache, one subdirectory per account
    /// (`<cache_dir>/<account_id>/`). Need not be durable — a lost cache simply
    /// re-fetches from the homeserver. Defaults to the platform cache
    /// directory's `axon-server/media`.
    #[serde(default = "default_media_cache_dir")]
    pub cache_dir: PathBuf,
    /// Durable staging directory for client-originated media uploads. Pending
    /// uploads are in-flight local mutations, so they live under the platform
    /// data directory rather than the disposable cache. Defaults to the platform
    /// data directory's `axon-server/uploads`.
    #[serde(default = "default_media_uploads_dir")]
    pub uploads_dir: PathBuf,
    /// Total cache size cap, in bytes. When a fetch would push the cache over
    /// this, least-recently-used entries are evicted until it fits. With the
    /// cache disabled it still bounds the staging files of video and audio
    /// streams in flight (ADR 0139), so the stream-room checks apply either
    /// way. Defaults to 5 GiB.
    #[serde(default = "default_media_max_bytes")]
    pub max_bytes: u64,
    /// Per-object size cap, in bytes. A single media object larger than this is
    /// never cached (and the request is refused rather than buffered), so one
    /// object cannot blow the total cap or the process's memory. Defaults to
    /// 100 MiB.
    #[serde(default = "default_media_max_object_bytes")]
    pub max_object_bytes: u64,
    /// Upstream homeserver deadline for a media download, in seconds. Bounds a
    /// hung homeserver so a media request can't await unbounded.
    ///
    /// For images, files and thumbnails (the buffered path) **this bounds the
    /// entire download**, not just connection setup, so it must comfortably
    /// exceed the time to transfer a `max_object_bytes` object over the
    /// operator's link. For video and audio (the streamed path, ADR 0139) it
    /// bounds only the wait for a stream permit plus the wait for the upstream
    /// response headers, measured from when the request arrives; past it the
    /// request fails with `503`. A streamed body is bounded by
    /// `stall_timeout_secs` instead. Defaults to 60.
    #[serde(default = "default_media_fetch_timeout_secs")]
    pub fetch_timeout_secs: u64,
    /// Maximum number of buffered upstream media downloads (images, files and
    /// thumbnails) in flight at once. Because that path is not streaming, each
    /// in-flight download buffers its whole object in memory, so this caps
    /// aggregate download memory at roughly `max_concurrent_downloads ×
    /// max_object_bytes`; requests over the limit queue rather than being
    /// rejected. Streamed video and audio use `max_concurrent_streams`
    /// instead. Defaults to 16.
    #[serde(default = "default_media_max_concurrent_downloads")]
    pub max_concurrent_downloads: usize,
    /// Cancel a streamed video or audio download that delivers no bytes for
    /// this many seconds (ADR 0139). A streamed download has no total-duration
    /// limit, so a large file over a slow link keeps going as long as bytes
    /// keep arriving. Defaults to 30.
    #[serde(default = "default_media_stall_timeout_secs")]
    pub stall_timeout_secs: u64,
    /// Maximum number of streamed video and audio downloads open to the
    /// homeserver at once (ADR 0139). Separate from `max_concurrent_downloads`,
    /// because a streamed download holds its permit for minutes and must not
    /// queue images and avatars behind it. A request that cannot get a permit
    /// within `fetch_timeout_secs` fails with a retryable `503`. Defaults to 4.
    #[serde(default = "default_media_max_concurrent_streams")]
    pub max_concurrent_streams: usize,
    /// Largest video or audio object that is streamed, in bytes (ADR 0139). It
    /// replaces `max_object_bytes` for the streamed path, whose bytes go to
    /// disk as they arrive rather than through memory. Must not exceed
    /// `max_bytes - max_object_bytes`, so a streamed object can always fit
    /// beside the room kept for buffered media; startup rejects a larger value.
    /// When unset it defaults to 2 GiB, lowered to that bound for a smaller
    /// cache, so a deployment that shrank `max_bytes` keeps booting. Read it
    /// through [`MediaConfig::stream_byte_limit`].
    #[serde(default)]
    pub max_stream_bytes: Option<u64>,
    /// Maximum accepted client upload body, in bytes. Enforced while streaming
    /// the request to the staging directory. Defaults to 100 MiB. Each account
    /// stages at most the lower of this and its homeserver's `m.upload.size`,
    /// which it advertises as `media_upload_limit` (ADR 0143 section 6).
    #[serde(default = "default_media_max_upload_bytes")]
    pub max_upload_bytes: u64,
    /// Bounds the two ends of a staged upload, in seconds, each on its own:
    /// the wait for a staging writer, and finalisation (flushing the file to
    /// disk and recording it). The body in between is bounded by
    /// `upload_stall_timeout_secs` instead, so a large file over a slow link
    /// is not cut off while it keeps arriving (ADR 0143 section 5). Defaults
    /// to 60.
    #[serde(default = "default_media_upload_request_timeout_secs")]
    pub upload_request_timeout_secs: u64,
    /// Cancel a client's upload to staging when none of its body reaches the
    /// staging file for this many seconds (ADR 0143 section 5). Defaults
    /// to 60.
    #[serde(default = "default_media_upload_stall_timeout_secs")]
    pub upload_stall_timeout_secs: u64,
    /// Most bytes staging may hold on disk at once, across accounts: uploads
    /// being written, staged files, and files claimed by a send until they
    /// are deleted (ADR 0143 section 6). An upload that would pass it is
    /// refused with `503`. Unset, it is `max_concurrent_uploads ×
    /// max_upload_bytes`, room for the uploads in flight at once and not for
    /// a backlog of unsent files, which count until `staged_upload_ttl_secs`
    /// expires them. Read it through [`MediaConfig::staged_upload_budget`].
    #[serde(default)]
    pub max_staged_upload_bytes: Option<u64>,
    /// Wall-clock budget for the later homeserver upload, in seconds: a media
    /// send's room lookup and original upload (its event then has
    /// `sync.send_mutation_timeout_secs`, ADR 0142 section 8), the whole of a
    /// text send with link previews, and an avatar set. Defaults to 60.
    #[serde(default = "default_media_upstream_upload_timeout_secs")]
    pub upstream_upload_timeout_secs: u64,
    /// Cancel a media send's original upload to the homeserver when the
    /// transport takes no bytes of it for this many seconds (ADR 0143
    /// section 5). The original streams from its staged file, so a large file
    /// over a slow link keeps going as long as it keeps moving. A synchronous
    /// send is still bounded by `upstream_upload_timeout_secs` as a whole.
    /// Defaults to 60.
    #[serde(default = "default_media_upstream_upload_stall_timeout_secs")]
    pub upstream_upload_stall_timeout_secs: u64,
    /// How long the homeserver has to answer an original's upload once its
    /// last byte is sent, in seconds (ADR 0143 section 5). Raise it for a
    /// homeserver or storage provider that takes longer to finalise large
    /// media. Defaults to 60.
    #[serde(default = "default_media_upstream_upload_response_timeout_secs")]
    pub upstream_upload_response_timeout_secs: u64,
    /// Maximum number of media-send originals uploading to homeservers at once
    /// (ADR 0143 section 5). A send waits for a slot within its own deadline.
    /// Separate from `max_concurrent_uploads`, which bounds clients' uploads
    /// to staging. Defaults to 4.
    #[serde(default = "default_media_max_concurrent_upstream_uploads")]
    pub max_concurrent_upstream_uploads: usize,
    /// Generate thumbnails for staged image sends (ADR 0142). Image dimensions
    /// are still probed when disabled.
    #[serde(default = "default_media_send_thumbnails")]
    pub send_thumbnails: bool,
    /// Maximum number of client uploads streamed to disk concurrently. Requests
    /// over the limit queue rather than allocating unbounded writers. Defaults
    /// to 4.
    #[serde(default = "default_media_max_concurrent_uploads")]
    pub max_concurrent_uploads: usize,
    /// How long an unsent staged upload remains reusable before boot reconcile
    /// prunes it. Defaults to 24 hours.
    #[serde(default = "default_media_staged_upload_ttl_secs")]
    pub staged_upload_ttl_secs: u64,
}

/// OAuth 2.0 authorization-server settings (M14, ADR 0054).
///
/// Axon is its own OAuth 2.0 Authorization Server to its clients (public
/// clients, PKCE mandatory) and an OIDC Relying Party to Apple/Google/
/// Microsoft. Disabled by default so an existing deployment's behavior is
/// unchanged until an operator opts in.
#[derive(Debug, Clone, Deserialize)]
pub struct OauthConfig {
    /// Whether the `/v1/oauth/*` surface is served at all. When `false`,
    /// every oauth route 404s regardless of provider configuration. Defaults
    /// to `false`.
    #[serde(default)]
    pub enabled: bool,
    /// This axon instance's externally-reachable base URL (e.g.
    /// `https://myaxon.example.com`), used to build the upstream-provider
    /// callback URL and any links a client is redirected to. Required once
    /// `enabled` is `true`; validated at boot (`build_oauth_runtime`) so
    /// the error is human-readable (same pattern as `sync.store_key`).
    #[serde(default)]
    pub external_base_url: Option<String>,
    /// How long a minted access token verifies for, in seconds. A config
    /// default, not a settled policy decision — adjust freely. Defaults to
    /// 3600 (1 hour).
    #[serde(default = "default_oauth_access_token_ttl_secs")]
    pub access_token_ttl_secs: u64,
    /// How long a minted refresh token is redeemable for, in seconds.
    /// Defaults to 2,592,000 (30 days).
    #[serde(default = "default_oauth_refresh_token_ttl_secs")]
    pub refresh_token_ttl_secs: u64,
    /// Statically pre-registered OAuth clients (no dynamic client
    /// registration, RFC 7591). Defaults to empty, which means no client can
    /// complete Path A (an empty `redirect_uri` allow-list matches nothing).
    #[serde(default)]
    pub clients: Vec<OauthClientConfig>,
    /// Per-provider settings.
    #[serde(default)]
    pub providers: OauthProvidersConfig,
}

/// One statically pre-registered OAuth client.
#[derive(Debug, Clone, Deserialize)]
pub struct OauthClientConfig {
    /// The client's id, e.g. `axon-ios`.
    pub client_id: String,
    /// Exact-match allow-list of redirect URIs this client may request in
    /// Path A. Exact match, not prefix — a loose match would let a malicious
    /// app registered under the same `client_id` redirect an authorization
    /// code to itself.
    pub redirect_uris: Vec<String>,
}

/// Per-provider OIDC settings.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OauthProvidersConfig {
    /// Sign in with Apple browser login using deployment-owned credentials.
    #[serde(default)]
    pub apple: AppleOauthConfig,
    /// Google sign-in via `GenericOidcProvider`.
    #[serde(default)]
    pub google: GenericOauthProviderConfig,
    /// Microsoft (Azure AD) sign-in via `GenericOidcProvider`. Its
    /// multi-tenant endpoints (`common`/`organizations`/`consumers`) publish
    /// a `{tenantid}`-templated issuer, handled by `GenericOidcProvider`
    /// itself — not a config concern.
    #[serde(default)]
    pub microsoft: GenericOauthProviderConfig,
}

/// Config shared by Google and Microsoft — both are plain discovery-doc-driven
/// OIDC providers (`GenericOidcProvider`).
#[derive(Clone, Default, Deserialize)]
pub struct GenericOauthProviderConfig {
    /// Whether this provider is wired up. Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,
    /// The provider's OIDC issuer, e.g. `https://accounts.google.com`.
    /// Required when `enabled`; validated at oauth-runtime construction.
    #[serde(default)]
    pub issuer: Option<String>,
    /// The client id axon registered with this provider.
    #[serde(default)]
    pub client_id: Option<String>,
    /// The client secret axon registered with this provider. Stored as a
    /// plain string, not `pgp_sym_encrypt`'d — same reasoning as
    /// `sync.store_key`: nothing to recover, must stay cheap to read.
    #[serde(default)]
    pub client_secret: Option<String>,
}

pub(crate) fn redacted_option<T>(value: &Option<T>) -> Option<&'static str> {
    value.as_ref().map(|_| "[REDACTED]")
}

impl std::fmt::Debug for GenericOauthProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GenericOauthProviderConfig")
            .field("enabled", &self.enabled)
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &redacted_option(&self.client_secret))
            .finish()
    }
}

/// Independent browser and native Sign in with Apple settings.
#[derive(Clone, Default, Deserialize)]
pub struct AppleOauthConfig {
    /// Whether Apple browser sign-in is enabled. Defaults to `false`.
    #[serde(default)]
    pub enabled: bool,
    /// The web Services ID Apple issues, used as the OIDC `client_id` for the
    /// web (Path A) flow.
    #[serde(default)]
    pub client_id: Option<String>,
    /// Native app bundle ID(s) whose Sign-in-with-Apple SDK identity tokens
    /// (Path B) carry this as `aud` instead of `client_id`.
    #[serde(default)]
    pub native_audiences: Vec<String>,
    /// Enable the keyless native Apple challenge flow independently of browser SSO.
    #[serde(default)]
    pub native_enabled: bool,
    /// Apple Developer team id, used to sign the ES256 client-secret JWT.
    #[serde(default)]
    pub team_id: Option<String>,
    /// The signing key's key id (Apple Developer console).
    #[serde(default)]
    pub key_id: Option<String>,
    /// The PEM-encoded ES256 private key backing `key_id`.
    #[serde(default)]
    pub private_key: Option<String>,
    /// Alternative to inline PEM: a bounded, private regular file.
    #[serde(default)]
    pub private_key_path: Option<std::path::PathBuf>,
    /// This provider's callback URL, e.g.
    /// `https://myaxon.example.com/v1/oauth/apple/callback`.
    #[serde(default)]
    pub redirect_uri: Option<String>,
}

impl std::fmt::Debug for AppleOauthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppleOauthConfig")
            .field("enabled", &self.enabled)
            .field("client_id", &self.client_id)
            .field("native_audiences", &self.native_audiences)
            .field("native_enabled", &self.native_enabled)
            .field("team_id", &self.team_id)
            .field("key_id", &self.key_id)
            .field("private_key", &redacted_option(&self.private_key))
            .field("private_key_path", &redacted_option(&self.private_key_path))
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

fn default_oauth_access_token_ttl_secs() -> u64 {
    3600
}

fn default_oauth_refresh_token_ttl_secs() -> u64 {
    2_592_000
}

impl Default for OauthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            external_base_url: None,
            access_token_ttl_secs: default_oauth_access_token_ttl_secs(),
            refresh_token_ttl_secs: default_oauth_refresh_token_ttl_secs(),
            clients: Vec::new(),
            providers: OauthProvidersConfig::default(),
        }
    }
}

fn default_management_api() -> bool {
    true
}

fn default_web_client() -> bool {
    true
}

fn default_host() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn default_port() -> u16 {
    8080
}

fn default_max_connections() -> u32 {
    5
}

fn default_log_level() -> String {
    // Bare "info" is unusable for local dev: matrix-rust-sdk's crypto machinery
    // logs routine, expected conditions (a UTD whose key hasn't arrived yet, a
    // gossip request being served, a backup-downloaded room key that doesn't
    // decrypt) at info/warn, and a startup UTD-backfill sweep can emit thousands
    // of such lines in seconds. These two targets mute that noise while still
    // surfacing anything the SDK itself considers a real error.
    // `matrix_sdk::encryption::backups` (not `matrix_sdk_crypto::backups` —
    // verified against the actual log target; an older comment here/in
    // axon.toml.example named the wrong path) is the "couldn't decrypt a room
    // key we downloaded from backups" line specifically. The vendored SDK sums
    // those up in one warning per room under `matrix_sdk::encryption::backup_import`,
    // which this filter must keep showing (issue 1781).
    "info,matrix_sdk_crypto=error,matrix_sdk::encryption::backups=error".to_string()
}

/// Current project directory name — the `axon-server` binary, matching `axon-tui`.
const PROJECT_APPLICATION: &str = "axon-server";
/// Pre-rename project directory (`ProjectDirs::from("", "", "axon")`). Read as a
/// fallback so an upgrade does not look at an empty new data dir.
const LEGACY_PROJECT_APPLICATION: &str = "axon";
/// Filename inside the current platform config directory.
const PLATFORM_CONFIG_FILE: &str = "config.toml";
/// Filename inside the pre-rename platform config directory, and the CWD override.
const LEGACY_CONFIG_FILE: &str = "axon.toml";
/// Where the `.deb` and `.rpm` put the service's config (ADR 0116). The last
/// discovery tier on Unix, so a bare `axon-server <command>` on a packaged
/// install finds the configuration the service runs with.
#[cfg(unix)]
const SYSTEM_CONFIG_FILE: &str = "/etc/axon-server/config.toml";

/// The platform's Axon directory set — data / config / cache roots following OS
/// conventions (XDG on Linux, `~/Library` on macOS, Known Folders on Windows).
///
/// `None` when no home directory is discoverable (e.g. a stripped-environment
/// container); callers fall back to a CWD-relative path in that case.
fn project_dirs() -> Option<directories::ProjectDirs> {
    project_dirs_named(PROJECT_APPLICATION)
}

fn legacy_project_dirs() -> Option<directories::ProjectDirs> {
    project_dirs_named(LEGACY_PROJECT_APPLICATION)
}

fn project_dirs_named(application: &str) -> Option<directories::ProjectDirs> {
    directories::ProjectDirs::from("", "", application)
}

fn default_sync_data_dir() -> PathBuf {
    data_join(project_dirs(), "sync")
}

fn legacy_sync_data_dir() -> PathBuf {
    data_join(legacy_project_dirs(), "sync")
}

fn data_join(dirs: Option<directories::ProjectDirs>, child: &str) -> PathBuf {
    dirs.map(|d| d.data_dir().join(child))
        .unwrap_or_else(|| cwd_relative_fallback(child))
}

fn cache_join(dirs: Option<directories::ProjectDirs>, child: &str) -> PathBuf {
    dirs.map(|d| d.cache_dir().join(child))
        .unwrap_or_else(|| cwd_relative_fallback(child))
}

fn default_timeline_limit() -> u32 {
    20
}

fn default_live_event_buffer() -> usize {
    1024
}

fn default_ephemeral_event_types() -> Vec<String> {
    vec!["m.typing".to_owned(), "m.receipt".to_owned()]
}

fn default_send_mutation_timeout_secs() -> u64 {
    30
}

fn default_read_receipt_timeout_secs() -> u64 {
    30
}

fn default_typing_timeout_secs() -> u64 {
    10
}

fn default_membership_mutation_timeout_secs() -> u64 {
    15
}

fn default_room_entry_timeout_secs() -> u64 {
    30
}

fn default_backfill_enabled() -> bool {
    true
}

fn default_history_verify_enabled() -> bool {
    true
}

fn default_backfill_page_size() -> u32 {
    100
}

fn default_backfill_throttle_ms() -> u64 {
    1000
}

fn default_backfill_page_timeout_secs() -> u64 {
    30
}

fn default_backfill_idle_poll_secs() -> u64 {
    45
}

fn default_backfill_min_free_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}

fn default_backfill_min_free_percent() -> f64 {
    5.0
}

fn default_search_enabled() -> bool {
    true
}

fn default_search_index_path() -> PathBuf {
    data_join(project_dirs(), "search")
}

fn legacy_search_index_path() -> PathBuf {
    data_join(legacy_project_dirs(), "search")
}

fn default_search_index_batch_size() -> i64 {
    1000
}

fn default_search_writer_heap_mb() -> usize {
    50
}

fn default_search_max_concurrent_queries() -> usize {
    8
}

fn default_search_query_timeout_ms() -> u64 {
    10_000
}

fn default_media_enabled() -> bool {
    true
}

fn default_media_cache_dir() -> PathBuf {
    cache_join(project_dirs(), "media")
}

fn legacy_media_cache_dir() -> PathBuf {
    cache_join(legacy_project_dirs(), "media")
}

fn default_media_uploads_dir() -> PathBuf {
    data_join(project_dirs(), "uploads")
}

fn legacy_media_uploads_dir() -> PathBuf {
    data_join(legacy_project_dirs(), "uploads")
}

fn cwd_relative_fallback(child: &str) -> PathBuf {
    let path = PathBuf::from("axon-data").join(child);
    tracing::warn!(
        path = %path.display(),
        "could not resolve platform Axon directories; falling back to CWD-relative storage"
    );
    path
}

/// True when `path` is the pre-rename platform config file.
fn path_is_legacy_platform_config(path: &Path) -> bool {
    let Some(legacy) = Config::legacy_platform_config_path() else {
        return false;
    };
    same_path(path, &legacy)
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Apply the deprecated `sync.ephemeral_send_timeout_secs`, when set, to
/// whichever of its two replacements (issue #627) the file and environment
/// omit, so an existing config keeps the timeout it chose.
fn apply_legacy_ephemeral_timeout(figment: &Figment, sync: &mut SyncConfig) {
    let Some(secs) = sync.ephemeral_send_timeout_secs else {
        return;
    };
    if figment
        .find_value("sync.read_receipt_timeout_secs")
        .is_err()
    {
        sync.read_receipt_timeout_secs = secs;
    }
    if figment.find_value("sync.typing_timeout_secs").is_err() {
        sync.typing_timeout_secs = secs;
    }
}

/// Remap omitted dir keys onto the pre-rename `axon` layout.
///
/// When `force` is true (the loaded file *is* the legacy platform config),
/// every omitted key uses the old default. Otherwise each omitted key uses
/// the old default only if that path exists on disk and the current
/// `axon-server` path does not — so an env-only upgrade keeps finding its
/// SDK store, and a first install with neither tree still gets the new dirs.
/// Explicit file or env values are left alone.
fn apply_legacy_dir_defaults(figment: &Figment, config: &mut Config, force: bool) -> bool {
    let mut used = false;
    used |= remap_omitted_dir(
        figment,
        "sync.data_dir",
        &mut config.sync.data_dir,
        legacy_sync_data_dir,
        default_sync_data_dir,
        force,
    );
    used |= remap_omitted_dir(
        figment,
        "search.index_path",
        &mut config.search.index_path,
        legacy_search_index_path,
        default_search_index_path,
        force,
    );
    used |= remap_omitted_dir(
        figment,
        "media.cache_dir",
        &mut config.media.cache_dir,
        legacy_media_cache_dir,
        default_media_cache_dir,
        force,
    );
    used |= remap_omitted_dir(
        figment,
        "media.uploads_dir",
        &mut config.media.uploads_dir,
        legacy_media_uploads_dir,
        default_media_uploads_dir,
        force,
    );
    used
}

fn remap_omitted_dir(
    figment: &Figment,
    key: &str,
    slot: &mut PathBuf,
    legacy: fn() -> PathBuf,
    current: fn() -> PathBuf,
    force: bool,
) -> bool {
    if figment.find_value(key).is_ok() {
        return false;
    }
    let legacy_path = legacy();
    let current_path = current();
    // A leftover legacy *config* must not undo a completed data-dir move:
    // if the old tree is gone and the new one exists, keep the new default.
    if force {
        if !legacy_path.exists() && current_path.exists() {
            return false;
        }
        *slot = legacy_path;
        return true;
    }
    if legacy_path.exists() && !current_path.exists() {
        *slot = legacy_path;
        return true;
    }
    false
}

fn default_media_max_bytes() -> u64 {
    5 * 1024 * 1024 * 1024
}

fn default_media_max_object_bytes() -> u64 {
    100 * 1024 * 1024
}

fn default_media_fetch_timeout_secs() -> u64 {
    60
}

fn default_media_max_concurrent_downloads() -> usize {
    16
}

fn default_media_stall_timeout_secs() -> u64 {
    30
}

fn default_media_max_concurrent_streams() -> usize {
    4
}

/// The `max_stream_bytes` an operator gets by not setting it, before it is
/// lowered to fit the cache (see [`MediaConfig::stream_byte_limit`]).
const DEFAULT_MEDIA_MAX_STREAM_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn default_media_max_upload_bytes() -> u64 {
    100 * 1024 * 1024
}

fn default_media_upload_request_timeout_secs() -> u64 {
    60
}

fn default_media_upload_stall_timeout_secs() -> u64 {
    60
}

fn default_media_upstream_upload_timeout_secs() -> u64 {
    60
}

fn default_media_upstream_upload_stall_timeout_secs() -> u64 {
    60
}

fn default_media_upstream_upload_response_timeout_secs() -> u64 {
    60
}

fn default_media_max_concurrent_upstream_uploads() -> usize {
    4
}

fn default_media_send_thumbnails() -> bool {
    true
}

fn default_media_max_concurrent_uploads() -> usize {
    4
}

fn default_media_staged_upload_ttl_secs() -> u64 {
    24 * 60 * 60
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            allow_insecure_bind: false,
            bootstrap_web_allow_remote: false,
            web_client_url: None,
            bootstrap_web_auto: false,
            management_api: default_management_api(),
            web_client: default_web_client(),
            base_path: BasePath::root(),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

impl SyncConfig {
    /// Validate the sync settings that a running engine relies on.
    ///
    /// `timeline_limit` must be at least 1: a limited sliding-sync response then
    /// always carries events, so the hole it leaves can be told from the room's
    /// first window by those events' storage times (ADR 0140 decision 1).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.timeline_limit == 0 {
            return Err(ConfigError::Validation(
                "sync.timeline_limit must be at least 1".into(),
            ));
        }
        Ok(())
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            data_dir: default_sync_data_dir(),
            store_key: None,
            matrix_oauth: MatrixOAuthConfig::default(),
            timeline_limit: default_timeline_limit(),
            live_event_buffer: default_live_event_buffer(),
            ephemeral_event_types: default_ephemeral_event_types(),
            send_mutation_timeout_secs: default_send_mutation_timeout_secs(),
            read_receipt_timeout_secs: default_read_receipt_timeout_secs(),
            typing_timeout_secs: default_typing_timeout_secs(),
            ephemeral_send_timeout_secs: None,
            membership_mutation_timeout_secs: default_membership_mutation_timeout_secs(),
            room_entry_timeout_secs: default_room_entry_timeout_secs(),
            backfill_enabled: default_backfill_enabled(),
            history_verify_enabled: default_history_verify_enabled(),
            always_redecrypt_utds_on_startup: false,
            backfill_page_size: default_backfill_page_size(),
            backfill_target_depth: 0,
            backfill_throttle_ms: default_backfill_throttle_ms(),
            backfill_page_timeout_secs: default_backfill_page_timeout_secs(),
            backfill_idle_poll_secs: default_backfill_idle_poll_secs(),
            backfill_disk_guard_path: None,
            backfill_min_free_bytes: default_backfill_min_free_bytes(),
            backfill_min_free_percent: default_backfill_min_free_percent(),
            purge_on_leave: false,
        }
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            enabled: default_search_enabled(),
            index_path: default_search_index_path(),
            index_batch_size: default_search_index_batch_size(),
            build_throttle_ms: 0,
            writer_heap_mb: default_search_writer_heap_mb(),
            max_concurrent_queries: default_search_max_concurrent_queries(),
            query_timeout_ms: default_search_query_timeout_ms(),
        }
    }
}

impl MediaConfig {
    /// Validate the streamed-media limits (ADR 0139) before any cache opens.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.stall_timeout_secs == 0 {
            return Err(ConfigError::Validation(
                "media.stall_timeout_secs must be positive".into(),
            ));
        }
        if self.max_concurrent_streams == 0 {
            return Err(ConfigError::Validation(
                "media.max_concurrent_streams must be positive".into(),
            ));
        }
        // The streamed upload's bounds (ADR 0143 section 5).
        for (name, value) in [
            (
                "upload_request_timeout_secs",
                self.upload_request_timeout_secs,
            ),
            ("upload_stall_timeout_secs", self.upload_stall_timeout_secs),
            (
                "upstream_upload_stall_timeout_secs",
                self.upstream_upload_stall_timeout_secs,
            ),
            (
                "upstream_upload_response_timeout_secs",
                self.upstream_upload_response_timeout_secs,
            ),
            (
                "max_concurrent_upstream_uploads",
                self.max_concurrent_upstream_uploads as u64,
            ),
        ] {
            if value == 0 {
                return Err(ConfigError::Validation(format!(
                    "media.{name} must be positive"
                )));
            }
        }
        // An upload larger than the staging budget could never be staged.
        let budget = self.staged_upload_budget()?;
        if budget < self.max_upload_bytes {
            return Err(ConfigError::Validation(format!(
                "media.max_staged_upload_bytes ({budget}) must not be less than \
                 media.max_upload_bytes ({})",
                self.max_upload_bytes
            )));
        }
        // A streamed object larger than the reservable room could never be
        // reserved at all, so an explicit setting above it is a mistake.
        if let Some(max_stream_bytes) = self.max_stream_bytes {
            if max_stream_bytes == 0 {
                return Err(ConfigError::Validation(
                    "media.max_stream_bytes must be positive".into(),
                ));
            }
            let room = self.stream_reservation_room();
            if max_stream_bytes > room {
                return Err(ConfigError::Validation(format!(
                    "media.max_stream_bytes ({max_stream_bytes}) must not exceed \
                     media.max_bytes minus media.max_object_bytes ({room})"
                )));
            }
        }
        Ok(())
    }

    /// The staging budget (ADR 0143 section 6): `max_staged_upload_bytes`
    /// when set, else `max_concurrent_uploads × max_upload_bytes`. An
    /// explicit zero, or a default that overflows, is a configuration error.
    pub fn staged_upload_budget(&self) -> Result<u64, ConfigError> {
        match self.max_staged_upload_bytes {
            Some(0) => Err(ConfigError::Validation(
                "media.max_staged_upload_bytes must be positive".into(),
            )),
            Some(budget) => Ok(budget),
            None => u64::try_from(self.max_concurrent_uploads)
                .ok()
                .and_then(|writers| writers.checked_mul(self.max_upload_bytes))
                .ok_or_else(|| {
                    ConfigError::Validation(
                        "media.max_concurrent_uploads × media.max_upload_bytes overflows; \
                         set media.max_staged_upload_bytes"
                            .into(),
                    )
                }),
        }
    }

    /// The most that in-flight stream reservations may hold together:
    /// `max_bytes - max_object_bytes`, so there is always room for one
    /// buffered object beside them (ADR 0139 section 3).
    pub fn stream_reservation_room(&self) -> u64 {
        self.max_bytes.saturating_sub(self.max_object_bytes)
    }

    /// The largest video or audio object that is streamed: `max_stream_bytes`
    /// when set (which [`validate`](Self::validate) keeps within
    /// [`stream_reservation_room`](Self::stream_reservation_room)), else 2 GiB
    /// lowered to that room.
    pub fn stream_byte_limit(&self) -> u64 {
        self.max_stream_bytes
            .unwrap_or_else(|| DEFAULT_MEDIA_MAX_STREAM_BYTES.min(self.stream_reservation_room()))
    }

    /// Whether video and audio stream (ADR 0139) or stay on the buffered path
    /// they used before streaming.
    ///
    /// An explicit `max_stream_bytes` always streams, under that limit. Unset,
    /// they stream only when the derived limit admits at least
    /// `max_object_bytes`, which the buffered path serves. Otherwise, in a
    /// cache smaller than about twice `max_object_bytes`, streaming would
    /// refuse objects the buffered path serves, or with no room at all refuse
    /// every one, so they stay buffered.
    pub fn streams_media(&self) -> bool {
        self.max_stream_bytes.is_some() || self.stream_byte_limit() >= self.max_object_bytes
    }
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            enabled: default_media_enabled(),
            cache_dir: default_media_cache_dir(),
            uploads_dir: default_media_uploads_dir(),
            max_bytes: default_media_max_bytes(),
            max_object_bytes: default_media_max_object_bytes(),
            fetch_timeout_secs: default_media_fetch_timeout_secs(),
            max_concurrent_downloads: default_media_max_concurrent_downloads(),
            stall_timeout_secs: default_media_stall_timeout_secs(),
            max_concurrent_streams: default_media_max_concurrent_streams(),
            max_stream_bytes: None,
            max_upload_bytes: default_media_max_upload_bytes(),
            upload_request_timeout_secs: default_media_upload_request_timeout_secs(),
            upload_stall_timeout_secs: default_media_upload_stall_timeout_secs(),
            max_staged_upload_bytes: None,
            upstream_upload_timeout_secs: default_media_upstream_upload_timeout_secs(),
            upstream_upload_stall_timeout_secs: default_media_upstream_upload_stall_timeout_secs(),
            upstream_upload_response_timeout_secs:
                default_media_upstream_upload_response_timeout_secs(),
            max_concurrent_upstream_uploads: default_media_max_concurrent_upstream_uploads(),
            send_thumbnails: default_media_send_thumbnails(),
            max_concurrent_uploads: default_media_max_concurrent_uploads(),
            staged_upload_ttl_secs: default_media_staged_upload_ttl_secs(),
        }
    }
}

/// What discovery found at the system-wide config path.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum SystemConfig {
    /// A file this user can read.
    Found,
    /// The file, or the directory it is in, is there and closed to this user.
    Unreadable,
    /// Nothing there, or something that is not a file.
    Absent,
}

/// Probe the system-wide config file at `path`.
///
/// "Permission denied" is kept apart from "absent": the packages make the file
/// `0600` in a `0750` directory, so to any other user a working install looks
/// like this, and the caller must not mistake it for a machine with no
/// configuration.
#[cfg(unix)]
fn system_config(path: &Path) -> SystemConfig {
    match std::fs::File::open(path).and_then(|file| file.metadata()) {
        // `open` succeeds on a directory too.
        Ok(metadata) if metadata.is_file() => SystemConfig::Found,
        Ok(_) => SystemConfig::Absent,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => SystemConfig::Unreadable,
        Err(_) => SystemConfig::Absent,
    }
}

impl Config {
    /// Load configuration from an optional TOML file plus environment overrides.
    ///
    /// Passing `None` skips the file layer and relies on environment variables
    /// and struct defaults — the common case for container deployments.
    pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
        let mut figment = Figment::new();

        if let Some(path) = path {
            figment = figment.merge(Toml::file(path));
        }

        figment = figment
            // Map the bare `DATABASE_URL` onto `database.url`.
            .merge(
                Env::raw()
                    .map(|key| {
                        if key == "DATABASE_URL" {
                            "database.url".into()
                        } else {
                            key.into()
                        }
                    })
                    .only(&["database.url"]),
            )
            // `AXON_`-prefixed vars take precedence; `__` denotes nesting.
            .merge(Env::prefixed("AXON_").split("__"));

        let mut config: Config = figment
            .extract()
            .map_err(|err| ConfigError::Figment(Box::new(err)))?;

        let mut problems = Vec::new();
        if let Err(error) = config.database.validate() {
            problems.push(error.validation_detail());
        }
        if let Err(error) = config.push.validate() {
            problems.push(error.validation_detail());
        }
        if let Err(error) = config.sync.validate() {
            problems.push(error.validation_detail());
        }
        if let Err(error) = config.media.validate() {
            problems.push(error.validation_detail());
        }
        if !problems.is_empty() {
            return Err(ConfigError::Validation(problems.join("; ")));
        }

        apply_legacy_ephemeral_timeout(&figment, &mut config.sync);

        if let Some(path) = path.filter(|p| path_is_legacy_platform_config(p)) {
            apply_legacy_dir_defaults(&figment, &mut config, true);
            config.legacy_config_path = Some(path.to_path_buf());
        } else {
            config.used_legacy_data_dirs = apply_legacy_dir_defaults(&figment, &mut config, false);
        }

        Ok(config)
    }

    /// Resolve a config file path, then [`load`](Config::load).
    ///
    /// The file is discovered from (see [`Config::discover_config_path`]): the `AXON_CONFIG`
    /// environment variable, else `./axon.toml`, else
    /// `<platform config dir>/config.toml`, else the pre-rename
    /// `<legacy platform config dir>/axon.toml`, else no file layer.
    pub fn load_default() -> Result<Config, ConfigError> {
        Self::load_from(None)
    }

    /// Load configuration, preferring an explicitly-supplied config file path
    /// (e.g. from the `--config` CLI flag) over environment/convention discovery.
    ///
    /// `Some(path)` uses that file directly; `None` falls back to
    /// [`discover_config_path`](Config::discover_config_path).
    pub fn load_from(explicit: Option<&Path>) -> Result<Config, ConfigError> {
        let path = match explicit {
            Some(path) => {
                if !path.exists() {
                    return Err(ConfigError::MissingConfigFile(path.to_path_buf()));
                }
                Some(path.to_path_buf())
            }
            None => Self::discover_config_path()?,
        };
        Config::load(path.as_deref())
    }

    /// Discover the config file path when none is passed explicitly:
    /// `AXON_CONFIG` if set, else `./axon.toml` if it exists, else
    /// `<platform config dir>/config.toml` if it exists, else the pre-rename
    /// `<legacy platform config dir>/axon.toml` if it exists, else on Unix the
    /// system-wide `/etc/axon-server/config.toml` if this user can read it,
    /// else `None`.
    ///
    /// The system-wide file is last because a user's own file should win over
    /// the machine's. It is the one tier that can exist and be unreadable; that
    /// is a `None` here, so a process configured from the environment still
    /// starts, and [`unreadable_system_config`](Config::unreadable_system_config)
    /// tells the two apart for a caller about to report "no configuration".
    ///
    /// A `None` here is what tells the binary "no configuration file is in
    /// place" — the signal `axon init` (ADR 0051) keys its first-run offer on,
    /// together with `unreadable_system_config`.
    pub fn discover_config_path() -> Result<Option<PathBuf>, ConfigError> {
        if let Ok(explicit) = std::env::var("AXON_CONFIG") {
            let path = PathBuf::from(explicit);
            if !path.exists() {
                return Err(ConfigError::MissingConfigFile(path));
            }
            return Ok(Some(path));
        }
        let cwd = PathBuf::from(LEGACY_CONFIG_FILE);
        if cwd.exists() {
            return Ok(Some(cwd));
        }
        if let Some(path) = Self::platform_config_path().filter(|p| p.exists()) {
            return Ok(Some(path));
        }
        if let Some(path) = Self::legacy_platform_config_path().filter(|p| p.exists()) {
            return Ok(Some(path));
        }
        #[cfg(unix)]
        if system_config(Path::new(SYSTEM_CONFIG_FILE)) == SystemConfig::Found {
            return Ok(Some(PathBuf::from(SYSTEM_CONFIG_FILE)));
        }
        Ok(None)
    }

    /// The system-wide config file, when it exists and this user cannot read it
    /// (a packaged install, seen by anyone but the service's user and root).
    ///
    /// Only meaningful after [`discover_config_path`](Config::discover_config_path)
    /// returned `None`. A caller that would otherwise say "no configuration
    /// found" or offer first-time setup reports
    /// [`ConfigError::UnreadableSystemConfig`] instead, so an operator on a
    /// working install is not led into generating a second config with a second
    /// `store_key`. Always `None` off Unix.
    pub fn unreadable_system_config() -> Option<PathBuf> {
        #[cfg(unix)]
        if system_config(Path::new(SYSTEM_CONFIG_FILE)) == SystemConfig::Unreadable {
            return Some(PathBuf::from(SYSTEM_CONFIG_FILE));
        }
        None
    }

    /// The platform config-dir target for a generated config
    /// (`<platform config dir>/config.toml`), regardless of whether it exists yet —
    /// the default write location for `axon init` (ADR 0051). `None` when no home
    /// directory is discoverable.
    pub fn platform_config_path() -> Option<PathBuf> {
        project_dirs().map(|d| d.config_dir().join(PLATFORM_CONFIG_FILE))
    }

    /// Pre-rename platform config path (`<legacy platform config dir>/axon.toml`).
    /// Still readable so an upgrade keeps using the existing file; `axon init`
    /// never writes here.
    pub fn legacy_platform_config_path() -> Option<PathBuf> {
        legacy_project_dirs().map(|d| d.config_dir().join(LEGACY_CONFIG_FILE))
    }

    /// True when `path` is the pre-rename platform config file.
    ///
    /// Used by `axon-server init` so `--force` cannot treat that file as a write
    /// target (ADR 0050 amendment: init writes only the current path).
    pub fn is_legacy_platform_config(path: &Path) -> bool {
        path_is_legacy_platform_config(path)
    }

    /// The socket address to bind, derived from `server.host` and `server.port`.
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.server.host, self.server.port)
    }
}

#[cfg(test)]
// figment's `Jail::expect_with` dictates a closure returning `figment::Error`,
// which is large; we cannot box it here.
#[allow(clippy::result_large_err)]
mod tests {
    #[test]
    fn database_deadlines_default_and_partial_override() {
        let config: super::DatabaseConfig = figment::Figment::from(Toml::string(
            "url = 'postgres://test@localhost/test'\n[timeouts]\nstatement_secs = 20",
        ))
        .extract()
        .expect("database config");
        config.validate().expect("valid deadlines");
        assert_eq!(config.max_connections, 5);
        assert_eq!(config.timeouts.statement_secs, 20);
        assert_eq!(config.timeouts.lock_secs, 3);
        assert_eq!(config.timeouts.acquire_secs, 5);
        assert_eq!(config.timeouts.maintenance_statement_secs, 120);
        assert_eq!(config.timeouts.migration_statement_secs, 600);
        assert_eq!(config.timeouts.idle_transaction_secs, 30);
    }

    #[test]
    fn database_deadlines_validate_file_and_environment_values() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("axon.toml", "[database]\nurl = 'postgres://test@localhost/test'\n[database.timeouts]\nstatement_secs = 0")?;
            assert!(Config::load(Some(Path::new("axon.toml"))).is_err());
            for (name, value) in [
                ("STATEMENT_SECS", "20"),
                ("LOCK_SECS", "4"),
                ("ACQUIRE_SECS", "6"),
                ("MAINTENANCE_STATEMENT_SECS", "240"),
                ("MIGRATION_STATEMENT_SECS", "1200"),
                ("IDLE_TRANSACTION_SECS", "40"),
            ] {
                jail.set_env(format!("AXON_DATABASE__TIMEOUTS__{name}"), value);
            }
            let config =
                Config::load(Some(Path::new("axon.toml"))).expect("environment overrides file");
            assert_eq!(config.database.timeouts.statement_secs, 20);
            assert_eq!(config.database.timeouts.lock_secs, 4);
            assert_eq!(config.database.timeouts.acquire_secs, 6);
            assert_eq!(config.database.timeouts.maintenance_statement_secs, 240);
            assert_eq!(config.database.timeouts.migration_statement_secs, 1200);
            assert_eq!(config.database.timeouts.idle_transaction_secs, 40);
            Ok(())
        });
    }

    /// ADR 0140 decision 1: a zero window would let a limited response carry
    /// no events, and the first-window test needs them.
    #[test]
    fn a_zero_timeline_limit_is_rejected_at_load() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "axon.toml",
                "[database]\nurl = 'postgres://test@localhost/test'\n[sync]\ntimeline_limit = 0",
            )?;
            let err = Config::load(Some(Path::new("axon.toml"))).expect_err("zero accepted");
            assert!(
                err.to_string()
                    .contains("sync.timeline_limit must be at least 1"),
                "{err}"
            );
            jail.set_env("AXON_SYNC__TIMELINE_LIMIT", "1");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("one is valid");
            assert_eq!(config.sync.timeline_limit, 1);
            Ok(())
        });
    }

    #[test]
    fn database_deadlines_reject_disabled_overflowing_and_reversed_limits() {
        for name in [
            "statement_secs",
            "lock_secs",
            "acquire_secs",
            "maintenance_statement_secs",
            "migration_statement_secs",
            "idle_transaction_secs",
        ] {
            for value in [0, 86_401, u32::MAX] {
                let config: super::DatabaseConfig = figment::Figment::from(Toml::string(&format!(
                    "url = 'postgres://test@localhost/test'\n[timeouts]\n{name} = {value}"
                )))
                .extract()
                .expect("parsed database config");
                assert!(config.validate().is_err(), "accepted {name} = {value}");
            }
        }
        for values in [
            "max_connections = 0",
            "[timeouts]\nstatement_secs = 121",
            "[timeouts]\nmigration_statement_secs = 119",
        ] {
            let config: super::DatabaseConfig = figment::Figment::from(Toml::string(&format!(
                "url = 'postgres://test@localhost/test'\n{values}"
            )))
            .extract()
            .expect("parsed database config");
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn redaction_preserves_presence_without_formatting_contents() {
        struct NoDebug;
        assert_eq!(super::redacted_option(&Some(NoDebug)), Some("[REDACTED]"));
        assert_eq!(super::redacted_option::<NoDebug>(&None), None);
    }

    #[test]
    fn apple_config_debug_redacts_inline_key_and_key_path_even_when_nested() {
        let mut config: super::Config = figment::Figment::from(Toml::string(
            "[database]\nurl = 'postgres://test@localhost/test'",
        ))
        .extract()
        .unwrap();
        config.oauth.providers.apple.private_key = Some("PRIVATE_SENTINEL".into());
        config.oauth.providers.apple.private_key_path = Some("PATH_SENTINEL".into());
        config.oauth.providers.google.client_secret = Some("GOOGLE_SECRET_SENTINEL".into());
        config.oauth.providers.microsoft.client_secret = Some("MICROSOFT_SECRET_SENTINEL".into());
        config.push.apns.private_key = Some("APNS_PRIVATE_SENTINEL".into());
        config.push.apns.private_key_path = Some("APNS_PATH_SENTINEL".into());
        config.push.fcm.private_key = Some("FCM_PRIVATE_SENTINEL".into());
        config.push.fcm.private_key_path = Some("FCM_PATH_SENTINEL".into());
        for output in [
            format!("{:?}", config.oauth.providers.apple),
            format!("{:?}", config.oauth.providers.google),
            format!("{:?}", config.oauth.providers.microsoft),
            format!("{:#?}", config),
        ] {
            assert!(!output.contains("PRIVATE_SENTINEL"));
            assert!(!output.contains("PATH_SENTINEL"));
            assert!(!output.contains("GOOGLE_SECRET_SENTINEL"));
            assert!(!output.contains("MICROSOFT_SECRET_SENTINEL"));
            assert!(!output.contains("APNS_PRIVATE_SENTINEL"));
            assert!(!output.contains("APNS_PATH_SENTINEL"));
            assert!(!output.contains("FCM_PRIVATE_SENTINEL"));
            assert!(!output.contains("FCM_PATH_SENTINEL"));
            assert!(output.contains("[REDACTED]"));
        }
    }

    #[test]
    fn a_partial_push_provider_fails_during_load_without_the_key() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_PUSH__APNS__TEAM_ID", "TEAM");
            jail.set_env("AXON_PUSH__APNS__PRIVATE_KEY", "PRIVATE_SENTINEL");
            let error = Config::load(None).expect_err("partial push").to_string();
            assert!(error.contains("push.apns"), "{error}");
            assert!(!error.contains("PRIVATE_SENTINEL"), "{error}");
            jail.set_env("AXON_PUSH__APNS__TEAM_ID", " ");
            jail.set_env("AXON_PUSH__APNS__PRIVATE_KEY", "");
            Config::load(None).expect("whitespace-only push field is empty");
            Ok(())
        });
    }

    use super::*;

    #[test]
    fn defaults_apply_with_only_database_url() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            let config = Config::load(None).expect("load");
            assert_eq!(config.server.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
            assert_eq!(config.server.port, 8080);
            assert_eq!(config.database.max_connections, 5);
            assert_eq!(
                config.log.level,
                "info,matrix_sdk_crypto=error,matrix_sdk::encryption::backups=error"
            );
            assert_eq!(config.database.url, "postgres://u:p@localhost/db");
            Ok(())
        });
    }

    #[test]
    fn allow_insecure_bind_defaults_false_and_parses_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            assert!(!Config::load(None).expect("load").server.allow_insecure_bind);

            jail.set_env("AXON_SERVER__ALLOW_INSECURE_BIND", "true");
            assert!(Config::load(None).expect("load").server.allow_insecure_bind);
            Ok(())
        });
    }

    #[test]
    fn bootstrap_web_allow_remote_defaults_false_and_parses_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            assert!(
                !Config::load(None)
                    .expect("load")
                    .server
                    .bootstrap_web_allow_remote
            );

            jail.set_env("AXON_SERVER__BOOTSTRAP_WEB_ALLOW_REMOTE", "true");
            assert!(
                Config::load(None)
                    .expect("load")
                    .server
                    .bootstrap_web_allow_remote
            );
            Ok(())
        });
    }

    #[test]
    fn bootstrap_web_auto_defaults_false_and_parses_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            assert!(!Config::load(None).expect("load").server.bootstrap_web_auto);

            jail.set_env("AXON_SERVER__BOOTSTRAP_WEB_AUTO", "true");
            assert!(Config::load(None).expect("load").server.bootstrap_web_auto);
            Ok(())
        });
    }

    #[test]
    fn web_client_url_defaults_none_and_parses_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            assert!(Config::load(None)
                .expect("load")
                .server
                .web_client_url
                .is_none());

            jail.set_env("AXON_SERVER__WEB_CLIENT_URL", "https://axon.example/app");
            assert_eq!(
                Config::load(None)
                    .expect("load")
                    .server
                    .web_client_url
                    .as_deref(),
                Some("https://axon.example/app")
            );
            Ok(())
        });
    }

    #[test]
    fn startup_utd_redecrypt_defaults_false_and_parses_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            assert!(
                !Config::load(None)
                    .expect("load")
                    .sync
                    .always_redecrypt_utds_on_startup
            );

            jail.set_env("AXON_SYNC__ALWAYS_REDECRYPT_UTDS_ON_STARTUP", "true");
            assert!(
                Config::load(None)
                    .expect("load")
                    .sync
                    .always_redecrypt_utds_on_startup
            );
            Ok(())
        });
    }

    #[test]
    fn missing_database_url_is_an_error() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            assert!(Config::load(None).is_err());
            Ok(())
        });
    }

    #[test]
    fn env_overrides_file_and_defaults() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.create_file(
                "axon.toml",
                r#"
                    [server]
                    port = 7000
                    [database]
                    url = "postgres://file@localhost/db"
                "#,
            )?;
            jail.set_env("AXON_SERVER__PORT", "9090");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            // env beats file
            assert_eq!(config.server.port, 9090);
            // file value used where env absent
            assert_eq!(config.database.url, "postgres://file@localhost/db");
            Ok(())
        });
    }

    #[test]
    fn management_api_defaults_on_and_can_be_switched_off() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://env@localhost/db");
            assert!(Config::load(None).expect("load").server.management_api);

            jail.create_file(
                "axon.toml",
                r#"
                    [server]
                    management_api = false
                "#,
            )?;
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert!(!config.server.management_api);

            jail.set_env("AXON_SERVER__MANAGEMENT_API", "true");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert!(config.server.management_api, "env beats file");
            Ok(())
        });
    }

    #[test]
    #[cfg(unix)]
    fn system_config_is_found_absent_or_refused() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        figment::Jail::expect_with(|jail| {
            let dir = jail.directory().join("etc");
            let file = dir.join("config.toml");
            assert_eq!(system_config(&file), SystemConfig::Absent, "absent dir");

            jail.create_dir("etc")?;
            assert_eq!(system_config(&file), SystemConfig::Absent, "absent file");

            // `File::open` succeeds on a directory; it is still not a config.
            jail.create_dir("etc/config.toml")?;
            assert_eq!(system_config(&file), SystemConfig::Absent, "directory");
            std::fs::remove_dir(&file).expect("rmdir");

            jail.create_file("etc/config.toml", "")?;
            assert_eq!(system_config(&file), SystemConfig::Found, "readable");

            // The packaged layout as another user sees it: a directory that
            // cannot be searched. Root ignores the mode bits, so there is
            // nothing to assert when the suite runs as root, which the owner
            // of the file just created tells us.
            let running_as_root = std::fs::metadata(&file).expect("metadata").uid() == 0;
            let closed = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&dir, closed).expect("chmod");
            let refused = system_config(&file);
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
            if !running_as_root {
                assert_eq!(refused, SystemConfig::Unreadable);
            }
            Ok(())
        });
    }

    #[test]
    fn web_client_defaults_on_and_can_be_switched_off() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://env@localhost/db");
            assert!(Config::load(None).expect("load").server.web_client);

            jail.create_file(
                "axon.toml",
                r#"
                    [server]
                    web_client = false
                "#,
            )?;
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert!(!config.server.web_client);

            jail.set_env("AXON_SERVER__WEB_CLIENT", "true");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert!(config.server.web_client, "env beats file");
            Ok(())
        });
    }

    #[test]
    fn base_path_defaults_to_the_root_and_is_normalised_at_load() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://env@localhost/db");
            assert!(Config::load(None).expect("load").server.base_path.is_root());

            jail.create_file(
                "axon.toml",
                r#"
                    [server]
                    base_path = "/apps/axon/"
                "#,
            )?;
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert_eq!(config.server.base_path.as_str(), "/apps/axon");

            jail.set_env("AXON_SERVER__BASE_PATH", "/axon/");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert_eq!(config.server.base_path.as_str(), "/axon", "env beats file");

            jail.set_env("AXON_SERVER__BASE_PATH", "axon");
            let error = Config::load(Some(Path::new("axon.toml"))).expect_err("refused");
            assert!(
                error.to_string().contains("must begin with /"),
                "the reason reaches the operator: {error}"
            );
            Ok(())
        });
    }

    #[test]
    fn socket_addr_combines_host_and_port() {
        let config = Config {
            server: ServerConfig {
                host: IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
                port: 1234,
                allow_insecure_bind: false,
                bootstrap_web_allow_remote: false,
                web_client_url: None,
                bootstrap_web_auto: false,
                management_api: true,
                web_client: true,
                base_path: BasePath::root(),
            },
            database: DatabaseConfig {
                url: "x".into(),
                max_connections: 5,
                timeouts: DatabaseTimeouts::default(),
            },
            log: LogConfig::default(),
            sync: SyncConfig::default(),
            search: SearchConfig::default(),
            media: MediaConfig::default(),
            oauth: OauthConfig::default(),
            push: crate::push::PushConfig::default(),
            legacy_config_path: None,
            used_legacy_data_dirs: false,
        };
        assert_eq!(config.socket_addr().to_string(), "0.0.0.0:1234");
    }

    #[test]
    fn search_defaults_when_absent() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            // Pin the platform data root so the default resolves deterministically
            // regardless of the test runner's real HOME/XDG: Linux honors
            // XDG_DATA_HOME directly, and macOS's `directories` backend falls
            // back to $HOME when it's set (dirs-sys checks $HOME before the
            // OS's real passwd-database home). Windows' SHGetKnownFolderPath
            // can't be redirected via env vars at all, so it gets a
            // suffix-only check below instead of a exact-path one.
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            jail.set_env("XDG_DATA_HOME", "/xdg/data");
            let config = Config::load(None).expect("load");
            assert!(config.search.enabled);
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.search.index_path,
                    home.join("Library/Application Support/axon-server/search")
                );
            } else if cfg!(target_os = "linux") {
                assert_eq!(
                    config.search.index_path,
                    PathBuf::from("/xdg/data/axon-server/search")
                );
            } else {
                assert!(config
                    .search
                    .index_path
                    .ends_with("axon-server/data/search"));
            }
            assert_eq!(config.search.index_batch_size, 1000);
            assert_eq!(config.search.build_throttle_ms, 0);
            assert_eq!(config.search.writer_heap_mb, 50);
            Ok(())
        });
    }

    #[test]
    fn search_can_be_disabled_via_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_SEARCH__ENABLED", "false");
            assert!(!Config::load(None).expect("load").search.enabled);
            Ok(())
        });
    }

    #[test]
    fn media_defaults_when_absent() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            // Disposable cache defaults under the platform cache root, not the
            // data root; pinned the same way as search/sync (see the comment
            // there for why this works cross-platform).
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            jail.set_env("XDG_CACHE_HOME", "/xdg/cache");
            let config = Config::load(None).expect("load");
            assert!(config.media.enabled);
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.media.cache_dir,
                    home.join("Library/Caches/axon-server/media")
                );
                assert_eq!(
                    config.media.uploads_dir,
                    home.join("Library/Application Support/axon-server/uploads")
                );
            } else if cfg!(target_os = "linux") {
                assert_eq!(
                    config.media.cache_dir,
                    PathBuf::from("/xdg/cache/axon-server/media")
                );
                assert!(config.media.uploads_dir.ends_with("axon-server/uploads"));
            } else {
                assert!(config.media.cache_dir.ends_with("axon-server/cache/media"));
                assert!(config
                    .media
                    .uploads_dir
                    .ends_with("axon-server/data/uploads"));
            }
            assert_eq!(config.media.max_bytes, 5 * 1024 * 1024 * 1024);
            assert_eq!(config.media.max_object_bytes, 100 * 1024 * 1024);
            assert_eq!(config.media.fetch_timeout_secs, 60);
            assert_eq!(config.media.max_concurrent_downloads, 16);
            assert_eq!(config.media.stall_timeout_secs, 30);
            assert_eq!(config.media.max_concurrent_streams, 4);
            assert_eq!(config.media.max_stream_bytes, None);
            assert_eq!(config.media.stream_byte_limit(), 2 * 1024 * 1024 * 1024);
            assert_eq!(config.media.max_upload_bytes, 100 * 1024 * 1024);
            assert_eq!(config.media.upload_request_timeout_secs, 60);
            assert_eq!(config.media.upload_stall_timeout_secs, 60);
            assert_eq!(config.media.upstream_upload_timeout_secs, 60);
            assert_eq!(config.media.max_concurrent_uploads, 4);
            assert_eq!(config.media.max_staged_upload_bytes, None);
            assert_eq!(
                config.media.staged_upload_budget().unwrap(),
                4 * 100 * 1024 * 1024
            );
            assert_eq!(config.media.upstream_upload_stall_timeout_secs, 60);
            assert_eq!(config.media.upstream_upload_response_timeout_secs, 60);
            assert_eq!(config.media.max_concurrent_upstream_uploads, 4);
            assert_eq!(config.media.staged_upload_ttl_secs, 24 * 60 * 60);
            Ok(())
        });
    }

    #[test]
    fn media_can_be_disabled_and_sized_via_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_MEDIA__ENABLED", "false");
            jail.set_env("AXON_MEDIA__MAX_BYTES", "1048576");
            jail.set_env("AXON_MEDIA__MAX_UPLOAD_BYTES", "4096");
            let config = Config::load(None).expect("load");
            assert!(!config.media.enabled);
            assert_eq!(config.media.max_bytes, 1_048_576);
            assert_eq!(config.media.max_upload_bytes, 4096);
            Ok(())
        });
    }

    #[test]
    fn an_unset_stream_limit_shrinks_to_fit_a_small_cache() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            // 1 GiB cache, 100 MiB buffered objects: 924 MiB left for streams.
            jail.set_env("AXON_MEDIA__MAX_BYTES", "1073741824");
            let config = Config::load(None).expect("a shrunken cache still boots");
            assert_eq!(config.media.stream_byte_limit(), 924 * 1024 * 1024);
            assert!(config.media.streams_media());
            Ok(())
        });
    }

    #[test]
    fn an_explicit_stream_limit_must_fit_beside_buffered_media() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_MEDIA__MAX_BYTES", "1073741824");
            jail.set_env("AXON_MEDIA__MAX_STREAM_BYTES", "1073741824");
            let error = Config::load(None).expect_err("1 GiB cannot fit beside 100 MiB");
            assert!(
                error.to_string().contains("media.max_stream_bytes"),
                "{error}"
            );

            jail.set_env("AXON_MEDIA__MAX_STREAM_BYTES", "524288000");
            let config = Config::load(None).expect("500 MiB fits");
            assert_eq!(config.media.stream_byte_limit(), 524_288_000);
            Ok(())
        });
    }

    #[test]
    fn a_cache_too_small_for_streams_keeps_video_buffered() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            // 150 MiB cache, 100 MiB buffered objects: a 50 MiB stream limit
            // would refuse videos the buffered path serves.
            jail.set_env("AXON_MEDIA__MAX_BYTES", "157286400");
            let config = Config::load(None).expect("boots");
            assert!(!config.media.streams_media());

            // No room at all: every stream would be refused.
            jail.set_env("AXON_MEDIA__MAX_BYTES", "1048576");
            let config = Config::load(None).expect("boots");
            assert_eq!(config.media.stream_byte_limit(), 0);
            assert!(!config.media.streams_media());

            // An explicit limit is the operator's choice, and streams.
            jail.set_env("AXON_MEDIA__MAX_BYTES", "157286400");
            jail.set_env("AXON_MEDIA__MAX_STREAM_BYTES", "52428800");
            let config = Config::load(None).expect("50 MiB fits");
            assert!(config.media.streams_media());
            Ok(())
        });
    }

    #[test]
    fn stream_and_upload_concurrency_and_timeouts_must_be_positive() {
        for (name, value) in [
            ("AXON_MEDIA__MAX_CONCURRENT_STREAMS", "0"),
            ("AXON_MEDIA__STALL_TIMEOUT_SECS", "0"),
            ("AXON_MEDIA__MAX_STREAM_BYTES", "0"),
            ("AXON_MEDIA__UPSTREAM_UPLOAD_STALL_TIMEOUT_SECS", "0"),
            ("AXON_MEDIA__UPSTREAM_UPLOAD_RESPONSE_TIMEOUT_SECS", "0"),
            ("AXON_MEDIA__MAX_CONCURRENT_UPSTREAM_UPLOADS", "0"),
            ("AXON_MEDIA__UPLOAD_REQUEST_TIMEOUT_SECS", "0"),
            ("AXON_MEDIA__UPLOAD_STALL_TIMEOUT_SECS", "0"),
            ("AXON_MEDIA__MAX_STAGED_UPLOAD_BYTES", "0"),
        ] {
            figment::Jail::expect_with(|jail| {
                jail.clear_env();
                jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
                jail.set_env(name, value);
                assert!(Config::load(None).is_err(), "accepted {name} = {value}");
                Ok(())
            });
        }
    }

    /// ADR 0143 section 6: the staging budget follows the writer count and
    /// upload limit unless set, must hold one largest upload, and refuses a
    /// default that overflows instead of wrapping.
    #[test]
    fn staged_upload_budget_defaults_and_bounds() {
        let media = |writers: usize, max_upload: u64, budget: Option<u64>| MediaConfig {
            max_concurrent_uploads: writers,
            max_upload_bytes: max_upload,
            max_staged_upload_bytes: budget,
            ..MediaConfig::default()
        };
        assert_eq!(media(3, 1000, None).staged_upload_budget().unwrap(), 3000);
        assert_eq!(
            media(3, 1000, Some(1500)).staged_upload_budget().unwrap(),
            1500
        );
        assert!(media(3, 1000, Some(1500)).validate().is_ok());
        assert!(media(3, 1000, Some(1000)).validate().is_ok());
        assert!(media(3, 1000, Some(999)).validate().is_err());
        assert!(media(2, u64::MAX, None).staged_upload_budget().is_err());
        assert!(media(2, u64::MAX, None).validate().is_err());
        assert!(media(2, u64::MAX, Some(u64::MAX)).validate().is_ok());

        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_MEDIA__MAX_STAGED_UPLOAD_BYTES", "524288000");
            jail.set_env("AXON_MEDIA__UPLOAD_STALL_TIMEOUT_SECS", "90");
            let config = Config::load(None).expect("load");
            assert_eq!(config.media.staged_upload_budget().unwrap(), 524_288_000);
            assert_eq!(config.media.upload_stall_timeout_secs, 90);
            Ok(())
        });
    }

    #[test]
    fn sync_defaults_when_absent() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            // Durable state defaults under the platform data root; pinned the
            // same way as search/media (see the comment on search above for
            // why this works cross-platform).
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            jail.set_env("XDG_DATA_HOME", "/xdg/data");
            let config = Config::load(None).expect("load");
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.sync.data_dir,
                    home.join("Library/Application Support/axon-server/sync")
                );
            } else if cfg!(target_os = "linux") {
                assert_eq!(
                    config.sync.data_dir,
                    PathBuf::from("/xdg/data/axon-server/sync")
                );
            } else {
                assert!(config.sync.data_dir.ends_with("axon-server/data/sync"));
            }
            assert!(config.sync.store_key.is_none());
            assert_eq!(config.sync.matrix_oauth.request_timeout_secs, 15);
            assert!(config.sync.matrix_oauth.static_registrations.is_empty());
            assert_eq!(config.sync.send_mutation_timeout_secs, 30);
            assert_eq!(config.sync.read_receipt_timeout_secs, 30);
            assert_eq!(config.sync.typing_timeout_secs, 10);
            assert_eq!(config.sync.ephemeral_send_timeout_secs, None);
            assert_eq!(config.sync.membership_mutation_timeout_secs, 15);
            assert_eq!(config.sync.room_entry_timeout_secs, 30);
            Ok(())
        });
    }

    #[test]
    fn the_deprecated_ephemeral_timeout_fills_only_the_omitted_replacement() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.create_file(
                "axon.toml",
                r#"
                    [database]
                    url = "postgres://u:p@localhost/db"

                    [sync]
                    ephemeral_send_timeout_secs = 20
                    read_receipt_timeout_secs = 45
                "#,
            )?;
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert_eq!(config.sync.read_receipt_timeout_secs, 45);
            assert_eq!(config.sync.typing_timeout_secs, 20);

            // The environment counts as setting a key, the same as the file.
            jail.set_env("AXON_SYNC__TYPING_TIMEOUT_SECS", "5");
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert_eq!(config.sync.read_receipt_timeout_secs, 45);
            assert_eq!(config.sync.typing_timeout_secs, 5);
            Ok(())
        });
    }

    #[test]
    fn the_deprecated_ephemeral_timeout_still_works_alone_from_the_environment() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_SYNC__EPHEMERAL_SEND_TIMEOUT_SECS", "25");
            let config = Config::load(None).expect("load");
            assert_eq!(config.sync.read_receipt_timeout_secs, 25);
            assert_eq!(config.sync.typing_timeout_secs, 25);
            Ok(())
        });
    }

    #[test]
    fn matrix_oauth_registration_config_loads_from_toml() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.create_file(
                "axon.toml",
                r#"
                    [database]
                    url = "postgres://u:p@localhost/db"

                    [sync.matrix_oauth]
                    request_timeout_secs = 9

                    [sync.matrix_oauth.static_registrations.mas]
                    server_url = "https://auth.example.org/"
                    client_id = "public-client"
                "#,
            )?;
            let config = Config::load(Some(Path::new("axon.toml"))).expect("load");
            assert_eq!(config.sync.matrix_oauth.request_timeout_secs, 9);
            assert_eq!(
                config.sync.matrix_oauth.static_registrations,
                BTreeMap::from([(
                    "mas".to_owned(),
                    MatrixOAuthStaticRegistration {
                        server_url: "https://auth.example.org/".to_owned(),
                        client_id: "public-client".to_owned(),
                    },
                )])
            );
            Ok(())
        });
    }

    #[test]
    fn matrix_oauth_registration_config_loads_from_env() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            jail.set_env("AXON_SYNC__MATRIX_OAUTH__REQUEST_TIMEOUT_SECS", "7");
            jail.set_env(
                "AXON_SYNC__MATRIX_OAUTH__STATIC_REGISTRATIONS__MAS__SERVER_URL",
                "https://auth.example.org/",
            );
            jail.set_env(
                "AXON_SYNC__MATRIX_OAUTH__STATIC_REGISTRATIONS__MAS__CLIENT_ID",
                "public-client",
            );
            let config = Config::load(None).expect("load");
            assert_eq!(config.sync.matrix_oauth.request_timeout_secs, 7);
            assert_eq!(
                config.sync.matrix_oauth.static_registrations,
                BTreeMap::from([(
                    "mas".to_owned(),
                    MatrixOAuthStaticRegistration {
                        server_url: "https://auth.example.org/".to_owned(),
                        client_id: "public-client".to_owned(),
                    },
                )])
            );
            Ok(())
        });
    }

    // The XDG mapping (Linux and macOS; see the `_defaults_when_absent` tests
    // above, pinned via `HOME` / `XDG_DATA_HOME` / `XDG_CACHE_HOME` so they're
    // deterministic on both — Windows is documented in ADR 0050 but can't be
    // redirected via env vars, so it gets a suffix-only check there instead).
    // The tests below cover config-file discovery from the platform config dir
    // and CLI-path precedence.

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn config_file_discovered_from_platform_config_dir() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            // Point the XDG config root inside the jail so we can seed a file at
            // <config dir>/axon-server/config.toml and prove `discover_config_path`
            // finds it when neither AXON_CONFIG nor ./axon.toml is present. Pinned
            // via HOME/XDG_CONFIG_HOME the same way as the `_defaults_when_absent`
            // tests (Linux honors XDG_CONFIG_HOME; macOS's `directories` backend
            // honors $HOME). Windows' SHGetKnownFolderPath can't be redirected
            // via env vars at all, so this test is gated off there — running it
            // un-mocked would mean seeding (and asserting on) the real user's
            // AppData directory instead of a throwaway jail path.
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let cfg_home = jail.directory().join("cfg");
            jail.set_env("XDG_CONFIG_HOME", cfg_home.to_str().expect("utf8"));

            let config_dir = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/axon-server")
            } else {
                cfg_home.join("axon-server")
            };
            jail.create_dir(&config_dir)?;
            jail.create_file(
                config_dir.join("config.toml"),
                r#"
                    [database]
                    url = "postgres://cfgdir@localhost/db"
                "#,
            )?;
            let config = Config::load_default().expect("load");
            assert_eq!(config.database.url, "postgres://cfgdir@localhost/db");
            assert!(config.legacy_config_path.is_none());
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn legacy_config_file_discovered_when_new_path_absent() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let cfg_home = jail.directory().join("cfg");
            jail.set_env("XDG_CONFIG_HOME", cfg_home.to_str().expect("utf8"));
            jail.set_env("XDG_DATA_HOME", "/xdg/data");
            jail.set_env("XDG_CACHE_HOME", "/xdg/cache");

            let config_dir = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/axon")
            } else {
                cfg_home.join("axon")
            };
            jail.create_dir(&config_dir)?;
            jail.create_file(
                config_dir.join("axon.toml"),
                r#"
                    [database]
                    url = "postgres://legacy@localhost/db"
                "#,
            )?;
            let config = Config::load_default().expect("load");
            assert_eq!(config.database.url, "postgres://legacy@localhost/db");
            assert_eq!(
                config.legacy_config_path.as_deref(),
                Some(config_dir.join("axon.toml").as_path())
            );
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.sync.data_dir,
                    home.join("Library/Application Support/axon/sync")
                );
                assert_eq!(
                    config.search.index_path,
                    home.join("Library/Application Support/axon/search")
                );
                assert_eq!(
                    config.media.cache_dir,
                    home.join("Library/Caches/axon/media")
                );
                assert_eq!(
                    config.media.uploads_dir,
                    home.join("Library/Application Support/axon/uploads")
                );
            } else {
                assert_eq!(config.sync.data_dir, PathBuf::from("/xdg/data/axon/sync"));
                assert_eq!(
                    config.search.index_path,
                    PathBuf::from("/xdg/data/axon/search")
                );
                assert_eq!(
                    config.media.cache_dir,
                    PathBuf::from("/xdg/cache/axon/media")
                );
                assert_eq!(
                    config.media.uploads_dir,
                    PathBuf::from("/xdg/data/axon/uploads")
                );
            }
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn new_config_path_beats_legacy() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let cfg_home = jail.directory().join("cfg");
            jail.set_env("XDG_CONFIG_HOME", cfg_home.to_str().expect("utf8"));
            jail.set_env("XDG_DATA_HOME", "/xdg/data");

            let (new_dir, old_dir) = if cfg!(target_os = "macos") {
                (
                    home.join("Library/Application Support/axon-server"),
                    home.join("Library/Application Support/axon"),
                )
            } else {
                (cfg_home.join("axon-server"), cfg_home.join("axon"))
            };
            jail.create_dir(&new_dir)?;
            jail.create_dir(&old_dir)?;
            jail.create_file(
                new_dir.join("config.toml"),
                r#"
                    [database]
                    url = "postgres://new@localhost/db"
                "#,
            )?;
            jail.create_file(
                old_dir.join("axon.toml"),
                r#"
                    [database]
                    url = "postgres://legacy@localhost/db"
                "#,
            )?;
            let config = Config::load_default().expect("load");
            assert_eq!(config.database.url, "postgres://new@localhost/db");
            assert!(config.legacy_config_path.is_none());
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.sync.data_dir,
                    home.join("Library/Application Support/axon-server/sync")
                );
            } else {
                assert_eq!(
                    config.sync.data_dir,
                    PathBuf::from("/xdg/data/axon-server/sync")
                );
            }
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn env_only_uses_legacy_data_dir_when_it_exists_and_new_does_not() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let data_home = jail.directory().join("xdg-data");
            jail.set_env("XDG_DATA_HOME", data_home.to_str().expect("utf8"));
            jail.set_env(
                "XDG_CACHE_HOME",
                jail.directory().join("xdg-cache").to_str().expect("utf8"),
            );

            let (legacy_sync, new_search) = if cfg!(target_os = "macos") {
                (
                    home.join("Library/Application Support/axon/sync"),
                    home.join("Library/Application Support/axon-server/search"),
                )
            } else {
                (
                    data_home.join("axon").join("sync"),
                    data_home.join("axon-server").join("search"),
                )
            };
            std::fs::create_dir_all(&legacy_sync).expect("legacy sync dir");
            let config = Config::load(None).expect("load");
            assert_eq!(config.sync.data_dir, legacy_sync);
            assert!(config.used_legacy_data_dirs);
            assert!(config.legacy_config_path.is_none());
            assert_eq!(config.search.index_path, new_search);
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn env_only_prefers_new_data_dir_when_both_exist() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let data_home = jail.directory().join("xdg-data");
            jail.set_env("XDG_DATA_HOME", data_home.to_str().expect("utf8"));

            let (legacy_sync, new_sync) = if cfg!(target_os = "macos") {
                (
                    home.join("Library/Application Support/axon/sync"),
                    home.join("Library/Application Support/axon-server/sync"),
                )
            } else {
                (
                    data_home.join("axon").join("sync"),
                    data_home.join("axon-server").join("sync"),
                )
            };
            std::fs::create_dir_all(&legacy_sync).expect("legacy sync dir");
            std::fs::create_dir_all(&new_sync).expect("new sync dir");
            let config = Config::load(None).expect("load");
            assert_eq!(config.sync.data_dir, new_sync);
            assert!(!config.used_legacy_data_dirs);
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn env_only_explicit_data_dir_beats_legacy_on_disk() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("DATABASE_URL", "postgres://u:p@localhost/db");
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let data_home = jail.directory().join("xdg-data");
            jail.set_env("XDG_DATA_HOME", data_home.to_str().expect("utf8"));
            jail.set_env("AXON_SYNC__DATA_DIR", "/custom/sync");

            let legacy_sync = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/axon/sync")
            } else {
                data_home.join("axon").join("sync")
            };
            std::fs::create_dir_all(&legacy_sync).expect("legacy sync dir");
            let config = Config::load(None).expect("load");
            assert_eq!(config.sync.data_dir, PathBuf::from("/custom/sync"));
            assert!(!config.used_legacy_data_dirs);
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn legacy_config_keeps_explicit_data_dir() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let cfg_home = jail.directory().join("cfg");
            jail.set_env("XDG_CONFIG_HOME", cfg_home.to_str().expect("utf8"));
            jail.set_env("XDG_DATA_HOME", "/xdg/data");

            let config_dir = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/axon")
            } else {
                cfg_home.join("axon")
            };
            jail.create_dir(&config_dir)?;
            jail.create_file(
                config_dir.join("axon.toml"),
                r#"
                    [database]
                    url = "postgres://legacy@localhost/db"
                    [sync]
                    data_dir = "/custom/sync"
                "#,
            )?;
            let config = Config::load_default().expect("load");
            assert_eq!(config.sync.data_dir, PathBuf::from("/custom/sync"));
            if cfg!(target_os = "macos") {
                assert_eq!(
                    config.search.index_path,
                    home.join("Library/Application Support/axon/search")
                );
            } else {
                assert_eq!(
                    config.search.index_path,
                    PathBuf::from("/xdg/data/axon/search")
                );
            }
            Ok(())
        });
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn legacy_config_does_not_undo_moved_data_dir() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let home = jail.directory().join("home");
            jail.set_env("HOME", home.to_str().expect("utf8"));
            let cfg_home = jail.directory().join("cfg");
            jail.set_env("XDG_CONFIG_HOME", cfg_home.to_str().expect("utf8"));
            let data_home = jail.directory().join("xdg-data");
            jail.set_env("XDG_DATA_HOME", data_home.to_str().expect("utf8"));

            let (config_dir, new_sync) = if cfg!(target_os = "macos") {
                (
                    home.join("Library/Application Support/axon"),
                    home.join("Library/Application Support/axon-server/sync"),
                )
            } else {
                (
                    cfg_home.join("axon"),
                    data_home.join("axon-server").join("sync"),
                )
            };
            jail.create_dir(&config_dir)?;
            jail.create_file(
                config_dir.join("axon.toml"),
                r#"
                    [database]
                    url = "postgres://legacy@localhost/db"
                "#,
            )?;
            std::fs::create_dir_all(&new_sync).expect("new sync dir");
            let config = Config::load_default().expect("load");
            assert_eq!(config.sync.data_dir, new_sync);
            assert!(config.legacy_config_path.is_some());
            Ok(())
        });
    }

    #[test]
    fn explicit_path_beats_env_and_convention() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            // AXON_CONFIG points at one file; the explicit arg at another.
            jail.create_file(
                "env.toml",
                r#"
                    [database]
                    url = "postgres://env@localhost/db"
                "#,
            )?;
            jail.create_file(
                "explicit.toml",
                r#"
                    [database]
                    url = "postgres://explicit@localhost/db"
                "#,
            )?;
            jail.set_env("AXON_CONFIG", "env.toml");
            let config = Config::load_from(Some(Path::new("explicit.toml"))).expect("load");
            assert_eq!(config.database.url, "postgres://explicit@localhost/db");
            Ok(())
        });
    }

    #[test]
    fn explicit_missing_config_path_is_an_error() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            let err = Config::load_from(Some(Path::new("missing.toml"))).expect_err("missing");
            assert!(
                matches!(err, ConfigError::MissingConfigFile(path) if path == Path::new("missing.toml"))
            );
            Ok(())
        });
    }

    #[test]
    fn axon_config_missing_path_is_an_error() {
        figment::Jail::expect_with(|jail| {
            jail.clear_env();
            jail.set_env("AXON_CONFIG", "missing-env.toml");
            let err = Config::load_default().expect_err("missing");
            assert!(
                matches!(err, ConfigError::MissingConfigFile(path) if path == Path::new("missing-env.toml"))
            );
            Ok(())
        });
    }
}
