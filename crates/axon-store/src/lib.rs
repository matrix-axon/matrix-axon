//! Postgres-backed event store, room state, and account data.
//!
//! `axon-store` owns all Postgres connections. Other crates (notably
//! `axon-api`) consume a cheaply-cloneable [`Store`] handle rather than talking
//! to the database directly. Migrations live under `migrations/` and are
//! embedded into the binary at compile time, so a deployed `axon` needs no
//! migration files on disk.

mod accounts;
mod avatar_media;
mod backfill;
#[cfg(any(test, feature = "bridge-spike"))]
mod bridge_retry;
#[cfg(any(test, feature = "bridge-spike"))]
pub use bridge_retry::BridgeRetry;
mod device_state;
mod display_names;
mod error;
mod event_visibility;
pub use avatar_media::{MemberAvatarLookup, MemberAvatarObservation};
mod events;
mod history_verify;
mod image_pack_management;
mod image_packs;
mod inline_media;
mod instance_preferences;
mod invites;
mod matrix_oauth_acquire;
mod media_sends;
mod media_uploads;
pub mod megolm_replay;
mod member_counts;
mod member_snapshots;
mod message_send_receipts;
pub use member_snapshots::{MemberListing, SnapshotMember};
mod migrations;
mod notification_modes;
mod oauth_authorization_requests;
mod oauth_bind_requests;
mod oauth_identities;
mod oauth_native;
mod oauth_refresh_tokens;
mod polls;
mod push;
mod room_detail_acquisition;
mod room_previews;
mod room_summary_discovery;
mod rooms;
mod search;
mod space_browse;
mod space_discovery;
mod space_graph;
mod spaces;
mod state;
mod timeline_gaps;
mod tokens;
mod unread;
mod upstream_reconcile;

pub use accounts::{
    Account, AccountAuthKind, AccountState, MatrixOAuthRegistration, OwnIdentityUpdate,
    StoredAccountSession,
};
pub use backfill::{AccountBackfillProgress, PageSpeed, RoomBackfillFailure, RoomBackfillState};
pub use device_state::{DeviceStateRead, DeviceStateRow, DeviceStateUpsert};
pub use display_names::DisplayNameWrite;
pub use error::StoreError;
pub use events::{
    Decryption, EventCiphertext, EventCrypto, EventSenderTrust, LinkedEventRow, NewEvent,
    PendingUtd, PortalHistory, ReactionTally, RoomTimelinePosition, ThreadSummary, TimelineCursor,
    TimelineRow, TimelineWriteOutcome, UpsertedEvent, UtdReasonUpdate,
};
pub use history_verify::{
    HistoryVerifyCounts, HistoryVerifyRow, VerifyPageLookup, VerifyStop, VerifyStops, VerifyTotals,
    WalkGuard, WalkProgress, WalkStart, EMPTY_RUN, FLOOR_RUN, WALK_TIMEOUTS,
};
pub use image_pack_management::{EnabledImagePack, ImagePackListing, ListedImagePack};
pub use image_packs::{ImagePackRow, ImagePackSnapshot};
pub use instance_preferences::InstancePreference;
pub use invites::{RoomInvite, RoomInviteSnapshot};
pub use matrix_oauth_acquire::{
    CommitMatrixOAuthAcquire, FinalizeMatrixOAuthAcquire, MatrixOAuthAcquireBreadcrumb,
    MatrixOAuthAcquireFinalization,
};
pub use media_sends::{
    MediaSendAcceptance, MediaSendAdmission, MediaSendAdmissionRequest, MediaSendConflict,
    MediaSendEvidence, MediaSendIdentity, MediaSendJob, MediaSendLogout, MediaSendMarker,
    MediaSendReconciliation, MediaSendRecord, MediaSendRecovery, MediaSendSettlement,
    MediaSendState, MediaSendThumbnail, QueuedMediaSend, SettledMediaSend,
};
pub use media_uploads::{
    MediaUpload, MediaUploadFootprint, MediaUploadKind, MediaUploadState, NewMediaUpload,
};
pub use member_counts::{MemberCountWrite, RoomMemberCounts};
pub use message_send_receipts::{MessageSendKey, MessageSendReceipt, MessageSendReservation};
pub use migrations::{embedded_migrations, EmbeddedMigration};
pub use oauth_authorization_requests::{AuthorizationRequest, NewAuthorizationRequest};
pub use oauth_bind_requests::BindRequest;
pub use oauth_identities::{IdentityRemoval, OauthIdentity};
pub use oauth_native::{
    IdentityRedemption, IdentityRedemptionRejection, NativeChallenge, NATIVE_CHALLENGE_TTL_SECS,
};
pub use oauth_refresh_tokens::{RedeemRefreshTokenError, RotatedRefreshToken};
pub use polls::{Poll, PollAnswer, PollRef, PollToEnd};
pub use push::{
    NewPushRegistration, PushRegistration, PushRegistrationOutcome, PushSendCheck, PushTarget,
};
pub use room_detail_acquisition::{
    DetailKind, DetailOutcome, DetailRow, DetailSnapshot, DetailWrite,
};
pub use room_previews::{RoomPreview, ROOM_PREVIEW_BODY_CHARS, ROOM_PREVIEW_SCAN_LIMIT};
pub use room_summary_discovery::{
    RoomSummarySnapshot, SummaryBegin, SummaryLimits, SummaryRefreshRow, SummaryStep, SummaryWrite,
};
pub use rooms::{RoomListRead, RoomSummary, RoomTag};
pub use search::{
    room_purge_sentinel, IndexableEvent, SearchOutboxEntry, SEARCH_OUTBOX_PURGE,
    SEARCH_OUTBOX_ROOM_PURGE_PREFIX,
};
pub use space_browse::{
    space_browse_via, valid_space_browse_server_name, DiscoveredSpaceMembership, SpaceBrowseLink,
    SPACE_BROWSE_MAX_DEPTH, SPACE_BROWSE_MAX_PAGE, SPACE_BROWSE_TTL,
};
pub use space_discovery::{
    CrawlBegin, CrawlLimits, CrawlPosition, CrawlStep, CrawlWrite, DiscoveredEntry, DiscoveredRow,
    HierarchyDepth, SpaceCrawlRow, SpaceCrawlSnapshot,
};
pub use space_graph::{SpaceGraphKey, SpaceGraphLink, SpaceGraphPage, SPACE_GRAPH_MAX_PAGE};
pub use spaces::{
    SpaceChildRow, SpaceHierarchyCursor, SpaceHierarchyPage, SpaceHierarchyRow, SpaceParentRow,
    SPACE_HIERARCHY_MAX_PAGE,
};
pub use state::{
    AccountDataRow, AccountDataUpsert, MemberRedaction, ProjectedMember, RoomMetadataStateRow,
    RoomStateChanges, RoomStateRedaction, RoomStateRow, RoomStateUpsert, UnappliedStateRedaction,
    STATE_REDACTION_PAGE_SIZE,
};
pub use timeline_gaps::{
    is_stream_token, GapCheck, GapOrigin, GapPageLookup, GapTotals, HistoryGapCounts, HoleStart,
    LagMark, TimelineGap,
};
pub use tokens::{
    IssuedOAuthTokenPair, IssuedToken, OAuthSession, Token, TokenRevocation, VerifiedToken,
};
pub use unread::RoomUnreadCounts;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_core::{DatabaseConfig, DatabaseTimeouts};
use sqlx_postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::sync::{Mutex, Notify};

/// A handle to the Axon Postgres database.
///
/// Cheap to [`Clone`] (the underlying pool is reference-counted), so it can be
/// shared across axum handlers via router state.
#[derive(Debug, Clone)]
pub struct Store {
    pool: PgPool,
    // Hot reads have the configured concurrency, independently of auth/sync.
    read_pool: PgPool,
    status_pool: PgPool,
    index_pool: PgPool,
    // One connection, shared by all clones. Bulk work cannot take ordinary
    // connections away from authentication, sync, or request handlers.
    maintenance_pool: PgPool,
    refresh_sweep: Arc<Mutex<Option<Instant>>>,
    purge_retry_cursor: Arc<Mutex<Option<(uuid::Uuid, String)>>>,
    purge_wakeup: Arc<Notify>,
    // How far a device-state delta reaches behind its cursor (ADR 0131).
    device_state_overlap: chrono::Duration,
    // How far a room-list delta reaches behind its cursor (ADR 0134).
    room_list_overlap: chrono::Duration,
}

impl Store {
    /// Reuse ordinary write operations from a bulk worker without borrowing
    /// connections from sync or authentication. Each operation still acquires
    /// its own connection and uses the configured database deadlines.
    pub fn with_bulk_writes(&self) -> Self {
        Self {
            pool: self.maintenance_pool.clone(),
            ..self.clone()
        }
    }

    /// Run migrations and verify an ordinary connection; other pools open lazily.
    /// Servers use `connect_with_config` to verify their full capacity at startup.
    pub async fn connect(database_url: &str, max_connections: u32) -> Result<Store, StoreError> {
        Self::connect_inner(
            &DatabaseConfig {
                url: database_url.to_owned(),
                max_connections,
                timeouts: DatabaseTimeouts::default(),
            },
            false,
        )
        .await
    }

    /// Open bounded ordinary, heavy-read, and maintenance pools from configuration.
    /// Migrations run first on a temporary pool with their own longer deadline.
    pub async fn connect_with_config(config: &DatabaseConfig) -> Result<Store, StoreError> {
        Self::connect_inner(config, true).await
    }

    /// Short-lived commands need one ordinary connection, not the server budget.
    /// Other pools stay lazy and keep the same deadlines if used.
    pub async fn connect_for_cli(config: &DatabaseConfig) -> Result<Store, StoreError> {
        Self::connect_inner(config, false).await
    }

    async fn connect_inner(config: &DatabaseConfig, verify_all: bool) -> Result<Store, StoreError> {
        config.validate()?;
        let migration_pool = Self::configured_pool(
            config,
            1,
            config.timeouts.migration_statement_secs,
            config.timeouts.migration_statement_secs,
            "axon-migrations",
        )?;
        // Before migrating, so a database Axon cannot serve is left untouched.
        let encoding = sqlx_core::query_scalar::query_scalar::<_, String>(
            "SELECT current_setting('server_encoding')",
        )
        .fetch_one(&migration_pool)
        .await
        .map_err(StoreError::from)
        .and_then(require_utf8);
        if encoding.is_err() {
            migration_pool.close().await;
        }
        encoding?;
        tracing::info!("running database migrations");
        let result = migrations::embedded_migrator()?.run(&migration_pool).await;
        migration_pool.close().await;
        result?;

        let pool = Self::configured_pool(
            config,
            config.max_connections,
            config.timeouts.statement_secs,
            config.timeouts.lock_secs,
            "axon",
        )?;
        let read_pool = Self::configured_pool(
            config,
            config.max_connections,
            config.timeouts.statement_secs,
            config.timeouts.lock_secs,
            "axon-reads",
        )?;
        let status_pool = Self::configured_pool(
            config,
            1,
            config.timeouts.statement_secs,
            config.timeouts.lock_secs,
            "axon-status",
        )?;
        let maintenance_pool = Self::configured_pool(
            config,
            1,
            config.timeouts.maintenance_statement_secs,
            config.timeouts.lock_secs,
            "axon-maintenance",
        )?;
        let index_pool = Self::configured_pool(
            config,
            1,
            config.timeouts.maintenance_statement_secs,
            config.timeouts.lock_secs,
            "axon-index",
        )?;
        // Servers reserve the entire configured budget before reporting readiness.
        // CLI/test connections verify only the ordinary pool and leave others lazy.
        // Holding all server leases detects insufficient PostgreSQL slots at boot.
        let pools = [
            &pool,
            &read_pool,
            &status_pool,
            &maintenance_pool,
            &index_pool,
        ];
        let mut leases = Vec::new();
        for (index, candidate) in pools.iter().enumerate() {
            let required = if verify_all {
                candidate.options().get_max_connections()
            } else {
                u32::from(index == 0)
            };
            for _ in 0..required {
                match candidate.acquire().await {
                    Ok(connection) => leases.push(connection),
                    Err(error) => {
                        drop(leases);
                        for opened in pools {
                            opened.close().await;
                        }
                        return Err(error.into());
                    }
                }
            }
        }
        drop(leases);
        tracing::info!(
            max_connections = config.max_connections,
            full_capacity_verified = verify_all,
            statement_secs = config.timeouts.statement_secs,
            maintenance_statement_secs = config.timeouts.maintenance_statement_secs,
            migration_statement_secs = config.timeouts.migration_statement_secs,
            lock_secs = config.timeouts.lock_secs,
            acquire_secs = config.timeouts.acquire_secs,
            idle_transaction_secs = config.timeouts.idle_transaction_secs,
            "database pools verified; status and indexing isolated from hot reads and maintenance"
        );

        Ok(Store {
            pool,
            read_pool,
            status_pool,
            index_pool,
            maintenance_pool,
            refresh_sweep: Arc::new(Mutex::new(None)),
            purge_retry_cursor: Arc::new(Mutex::new(None)),
            purge_wakeup: Arc::new(Notify::new()),
            device_state_overlap: device_state::overlap_for(config.timeouts.statement_secs),
            room_list_overlap: rooms::room_list_overlap_for(
                config.timeouts.maintenance_statement_secs,
            ),
        })
    }

    /// Developer repair uses the same longer lock and statement budget as migrations.
    pub fn migration_pool(config: &DatabaseConfig) -> Result<PgPool, StoreError> {
        config.validate()?;
        Self::configured_pool(
            config,
            1,
            config.timeouts.migration_statement_secs,
            config.timeouts.migration_statement_secs,
            "axon-db-repair",
        )
    }

    // Only called with validated configuration and internal pool sizes/deadlines.
    fn configured_pool(
        config: &DatabaseConfig,
        max_connections: u32,
        statement_secs: u32,
        lock_secs: u32,
        application_name: &str,
    ) -> Result<PgPool, StoreError> {
        let options = config
            .url
            .parse::<PgConnectOptions>()?
            .application_name(application_name);
        let idle_secs = config.timeouts.idle_transaction_secs;
        Ok(PgPoolOptions::new()
            .max_connections(max_connections)
            .acquire_timeout(Duration::from_secs(u64::from(config.timeouts.acquire_secs)))
            .after_connect(move |connection, _| {
                Box::pin(async move {
                    // Session initialization avoids poolers' unsupported startup
                    // `options` parameter. Every replacement passes this hook before
                    // becoming available to callers; acquisition bounds initialization.
                    //
                    // JIT is off because Axon's queries are short and index-driven,
                    // and on a large store the planner overestimates some of them
                    // past `jit_optimize_above_cost`: the media lookup then spent
                    // about 2.4 s compiling a statement that ran in about 50 ms,
                    // while it held a pool slot (#1294).
                    sqlx_core::query::query(
                        "SELECT set_config('statement_timeout', $1, false), \
                     set_config('lock_timeout', $2, false), \
                     set_config('idle_in_transaction_session_timeout', $3, false), \
                     set_config('jit', 'off', false)",
                    )
                    .bind(format!("{statement_secs}s"))
                    .bind(format!("{lock_secs}s"))
                    .bind(format!("{idle_secs}s"))
                    .execute(connection)
                    .await?;
                    Ok(())
                })
            })
            .connect_lazy_with(options))
    }

    /// Access the underlying connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Isolated status connection; progress cannot queue behind hot message reads.
    pub fn status_pool(&self) -> &PgPool {
        &self.status_pool
    }

    /// Hot-read pool with the same configured concurrency as the ordinary pool.
    /// It uses ordinary statement deadlines and cannot consume auth/sync slots.
    pub fn read_pool(&self) -> &PgPool {
        &self.read_pool
    }

    /// Every pool this store owns, for tests that check a session setting on
    /// all of them (#1294). The pattern is exhaustive, so a new field does not
    /// compile until it is listed here or marked as not a pool.
    #[doc(hidden)]
    pub fn pools(&self) -> [&PgPool; 5] {
        let Store {
            pool,
            read_pool,
            status_pool,
            index_pool,
            maintenance_pool,
            refresh_sweep: _,
            purge_retry_cursor: _,
            purge_wakeup: _,
            device_state_overlap: _,
            room_list_overlap: _,
        } = self;
        [pool, read_pool, status_pool, index_pool, maintenance_pool]
    }
}

// Axon writes UTF-8 and its SQL uses `U&'…'` literals above U+007F, which
// PostgreSQL cannot convert to SQL_ASCII (GH #803); LATIN1 and the like
// cannot store most Matrix text at all.
fn require_utf8(encoding: String) -> Result<(), StoreError> {
    if encoding == "UTF8" {
        Ok(())
    } else {
        Err(StoreError::UnsupportedEncoding(encoding))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_utf8_databases_are_accepted() {
        assert!(require_utf8("UTF8".into()).is_ok());
        for encoding in ["SQL_ASCII", "LATIN1", "WIN1252", "EUC_JP"] {
            let error = require_utf8(encoding.into()).expect_err(encoding);
            assert!(matches!(&error, StoreError::UnsupportedEncoding(e) if e == encoding));
            assert_eq!(error.diagnostic_reason(), "database_encoding");
            let message = error.to_string();
            assert!(message.contains(encoding), "{message}");
            assert!(message.contains("createdb -E UTF8"), "{message}");
            assert!(message.contains("pg_dump --encoding=UTF8"), "{message}");
        }
    }
}
