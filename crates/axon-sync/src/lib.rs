// A workspace `cargo build` turns on reqwest's `cookies` feature through the
// Matrix OAuth smoke crate. The unread watcher's spawned future then nests
// that HTTP stack deeply enough that proving `Send` overflows rustc's default
// recursion limit.
#![recursion_limit = "256"]
//! matrix-rust-sdk sync engine wrapper (Simplified Sliding Sync only).
//!
//! `axon-sync` owns the live connection to each account's homeserver. It builds
//! one matrix-rust-sdk [`Client`](matrix_sdk::Client) per account, authenticates
//! (login on first boot, session restore thereafter), and runs a
//! [`SyncService`](matrix_sdk_ui::sync_service::SyncService) — Simplified
//! Sliding Sync (MSC4186), no legacy `/sync`. Every synced timeline event is
//! persisted into the Postgres archive; events the SDK can't decrypt (UTDs) are
//! stored as ciphertext and back-filled by the re-decryption queue once their
//! megolm keys arrive (see [`redecrypt`]).
//!
//! The public surface is [`SyncEngine`]: start it with a `Store`, a
//! `SyncConfig`, and a cancellation token; it supervises a task per account and
//! restarts failed syncs with exponential backoff.

mod acquisition;
mod backfill;
mod backup;
mod backup_coverage;
mod bounded_body;
mod client;
mod devices;
mod direct_rooms;
mod discovery;
#[cfg(test)]
mod dispatch_boundary_spike;
mod display_names;
mod engine;
mod error;
mod gateway;
mod homeserver_gate;
mod insecure_devices;
mod lifecycle;
mod linked_event;
mod manager;
mod matrix_oauth;
mod matrix_oauth_acquire;
#[cfg(test)]
mod matrix_oauth_browser_tests;
mod matrix_oauth_device_grant;
mod matrix_oauth_flow;
mod matrix_oauth_grant;
mod media;
mod media_attempt;
mod media_reconcile;
mod media_stream;
mod media_upload;
pub use media_upload::OriginalUploads;
mod preview_generation;
pub use preview_generation::{AcquiredPreview, HomeserverPreviewGenerator, PreviewFailure};
mod megolm_replay;
mod member_counts;
mod member_profiles;
mod meta;
mod notification_settings;
mod own_identity;
mod polls;
mod push;
mod receipt_settle;
mod reconcile;
mod redecrypt;
mod room_details;
mod room_identity;
mod room_modes;
mod room_sweep;
mod session_rejection;
mod state_redaction;
mod supplementary_state;
mod sync_health;
mod trust;
mod upload_limits;
mod verification;

pub use acquisition::RoomDetailAcquisitions;
pub use backfill::BackfillHealth;
pub use backup::{BackupAction, BackupHealth, BackupSnapshot, BackupStateView, RecoveryStateView};
pub use devices::{DeviceInfo, DeviceList, DeviceListEngine, DeviceListError};
pub use engine::SyncEngine;
pub use error::{GatewayError, SyncError};
pub use gateway::{LeaveOutcome as GatewayLeaveOutcome, MediaSendBounds, SdkGateway};
pub use homeserver_gate::{BreakerSnapshot, GateSnapshot, HomeserverGates, InteractiveCall};
pub use insecure_devices::InsecureDevicesError;
pub use lifecycle::{AccountLifecycle, LifecycleError};
pub use linked_event::{LinkedEvent, LinkedEventError, LinkedEventReader};
pub use matrix_oauth::MatrixOAuthRegistrationManager;
pub use matrix_oauth_acquire::{
    MatrixOAuthAcquireEngine, MatrixOAuthAcquireError, MatrixOAuthAcquirePresentation,
    MatrixOAuthAcquireStage, MatrixOAuthAcquireState, MatrixOAuthBrowserStage,
    MatrixOAuthBrowserState,
};
pub use matrix_oauth_grant::{
    MatrixOAuthGrantEngine, MatrixOAuthGrantError, MatrixOAuthGrantPresentation,
    MatrixOAuthGrantStage, MatrixOAuthGrantState,
};
pub use media::SdkMediaProxy;
pub use member_profiles::{MemberProfile, MemberProfileEngine, MemberProfileError};
pub use redecrypt::RedecryptSummary;
pub use room_identity::{RoomIdentityEngine, RoomIdentityError};
pub use sync_health::{AccountSyncStatus, SyncHealth, SyncState};
pub use trust::{CurrentTrust, SenderTrustEngine, TrustBundle, TrustError, TrustSnapshot};
pub use upload_limits::UploadLimits;
pub use verification::{FlowStage, FlowState, VerificationEngine, VerifyError};
