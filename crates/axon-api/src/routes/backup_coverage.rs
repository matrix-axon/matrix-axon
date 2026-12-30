//! What a recovery reset would delete from the room-key backups, and importing
//! it first (ADR 0152).

use std::sync::Arc;

use axon_core::backup_coverage::{
    BackupComparison, BackupCoverage, BackupCoverageOutcome, BackupImport, BackupUnreadable,
    BackupVersionCoverage,
};
use axon_core::encryption_recovery::EncryptionRecoveryError as Error;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use super::encryption_recovery::api_error;
use crate::extract::Path;
use crate::lifecycle::AccountLifecycle;
use crate::response::{ApiError, ApiResponse, ErrorResponse};

/// The report's overall answer
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupCoverageOutcomeDto {
    /// The homeserver has no room-key backup.
    NoBackup,
    /// Axon decrypted every backup version and holds every key in them.
    Covered,
    /// A backup holds keys that Axon does not have in full.
    KeysAtRisk,
    /// Axon could not compare everything. Do not read this as safe.
    Uncertain,
}

/// How a backup version was compared with Axon's keys
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupComparisonDto {
    /// Axon decrypted the entries and compared the keys.
    Decrypted,
    /// Axon has no key for this version. The counts come from its unencrypted
    /// session ids and message indexes, and prove nothing.
    Metadata,
    /// The entries were not compared. See `unreadable_reason`.
    None,
}

/// Why a backup version was not compared
#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BackupUnreadableDto {
    UnsupportedAlgorithm,
    /// The version does not fit in what is left of the 128 MiB that Axon reads
    /// for one report. It can be small, if other versions used the rest.
    TooLarge,
    /// The version kept changing while Axon read it.
    Changed,
    TimedOut,
    ReadFailed,
}

/// Keys in one room that Axon does not have in full
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupRoomCoverageDto {
    pub room_id: String,
    pub missing: u64,
    pub narrower: u64,
}

/// One backup version a reset would delete
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupVersionCoverageDto {
    pub version: String,
    /// The homeserver's count of the keys in this version.
    pub total: u64,
    pub comparison: BackupComparisonDto,
    /// Present when `comparison` is `none`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unreadable_reason: Option<BackupUnreadableDto>,
    /// Keys Axon holds for at least the same messages.
    pub covered: u64,
    /// Keys Axon does not hold.
    pub missing: u64,
    /// Keys Axon holds only from a later message on.
    pub narrower: u64,
    /// Keys Axon could not read or match.
    pub unverified: u64,
    /// Whether an import can bring in any of the missing and narrower keys.
    /// Axon needs this version's key, and cannot merge a narrower key whose
    /// backed-up copy records a different sender.
    pub importable: bool,
    /// Up to 100 rooms with missing or narrower keys, most affected first.
    pub rooms: Vec<BackupRoomCoverageDto>,
}

/// What the room-key backups hold that Axon does not
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupCoverageDto {
    /// Identifies the versions and contents inspected. Pass it to
    /// `prepare_reset` to have the reset refused if they change.
    pub revision: String,
    pub outcome: BackupCoverageOutcomeDto,
    /// Whether every key in every version was decrypted and compared.
    /// `keys_at_risk` can come with `false`: more keys may be at risk.
    pub complete: bool,
    /// Whether `versions` is known to list every version a reset would delete.
    pub versions_complete: bool,
    /// Whether importing first would bring in keys that are at risk.
    pub can_import: bool,
    pub versions: Vec<BackupVersionCoverageDto>,
}

/// The result of an import from the room-key backup
#[derive(Debug, Serialize, ToSchema)]
pub struct BackupImportDto {
    /// Keys Axon lacked and now holds in full.
    pub imported: u64,
    /// Importable keys that Axon still does not hold in full.
    pub failed: u64,
    /// The inspected backups, compared again after the import.
    pub coverage: BackupCoverageDto,
}

impl From<BackupUnreadable> for BackupUnreadableDto {
    fn from(reason: BackupUnreadable) -> Self {
        match reason {
            BackupUnreadable::UnsupportedAlgorithm => Self::UnsupportedAlgorithm,
            BackupUnreadable::TooLarge => Self::TooLarge,
            BackupUnreadable::Changed => Self::Changed,
            BackupUnreadable::TimedOut => Self::TimedOut,
            BackupUnreadable::ReadFailed => Self::ReadFailed,
        }
    }
}

impl From<BackupVersionCoverage> for BackupVersionCoverageDto {
    fn from(version: BackupVersionCoverage) -> Self {
        let (comparison, unreadable_reason) = match version.comparison {
            BackupComparison::Decrypted => (BackupComparisonDto::Decrypted, None),
            BackupComparison::Metadata => (BackupComparisonDto::Metadata, None),
            BackupComparison::None(reason) => (BackupComparisonDto::None, Some(reason.into())),
        };
        Self {
            version: version.version,
            total: version.total,
            comparison,
            unreadable_reason,
            covered: version.covered,
            missing: version.missing,
            narrower: version.narrower,
            unverified: version.unverified,
            importable: version.importable > 0,
            rooms: version
                .rooms
                .into_iter()
                .map(|room| BackupRoomCoverageDto {
                    room_id: room.room_id,
                    missing: room.missing,
                    narrower: room.narrower,
                })
                .collect(),
        }
    }
}

impl From<BackupCoverage> for BackupCoverageDto {
    fn from(coverage: BackupCoverage) -> Self {
        Self {
            outcome: match coverage.outcome() {
                BackupCoverageOutcome::NoBackup => BackupCoverageOutcomeDto::NoBackup,
                BackupCoverageOutcome::Covered => BackupCoverageOutcomeDto::Covered,
                BackupCoverageOutcome::KeysAtRisk => BackupCoverageOutcomeDto::KeysAtRisk,
                BackupCoverageOutcome::Uncertain => BackupCoverageOutcomeDto::Uncertain,
            },
            complete: coverage.complete(),
            can_import: coverage.can_import(),
            versions_complete: coverage.versions_complete,
            revision: coverage.revision,
            versions: coverage.versions.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<BackupImport> for BackupImportDto {
    fn from(import: BackupImport) -> Self {
        Self {
            imported: import.imported,
            failed: import.failed,
            coverage: import.coverage.into(),
        }
    }
}

fn read_error(error: Error) -> ApiError {
    match error {
        Error::Upstream => ApiError::bad_gateway("could not read the room-key backups"),
        error => api_error(error),
    }
}

/// Check room-key backup coverage
///
/// Compares every room-key backup version that a recovery reset would delete
/// with the keys Axon holds, by session and first decryptable message. Changes
/// nothing. It downloads the backups and can take up to three minutes.
///
/// The report covers only the backups inspected, at the returned `revision`.
/// Other devices or key exports may hold further copies.
#[utoipa::path(
    get,
    operation_id = "backup_coverage",
    path = "/v1/accounts/{account_id}/backup/coverage",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    responses(
        (status = 200, description = "Coverage of the backups inspected", body = ApiResponse<BackupCoverageDto>),
        (status = 404, description = "No such account", body = ErrorResponse),
        (status = 409, description = "Account is not active", body = ErrorResponse),
        (status = 500, description = "Internal storage or service failure", body = ErrorResponse),
        (status = 502, description = "The homeserver did not answer for the current backup version", body = ErrorResponse),
        (status = 503, description = "Another check or import is running, or the account is busy", body = ErrorResponse),
    ),
    tag = "accounts",
)]
pub async fn coverage(
    State(lifecycle): State<Arc<dyn AccountLifecycle>>,
    Path(account_id): Path<Uuid>,
) -> Result<ApiResponse<BackupCoverageDto>, ApiError> {
    let coverage = lifecycle
        .backup_coverage(account_id)
        .await
        .map_err(read_error)?;
    Ok(ApiResponse::new(coverage.into()))
}

/// Import keys from the room-key backup
///
/// Brings in the keys Axon lacks or holds only from a later message on, from
/// the backup version this device has the key for, then compares again. It
/// never replaces a better local key and never changes the backup. Running it
/// again is safe. It can take up to seven minutes and continues if the caller
/// disconnects. Logging out or deleting the account ends it early.
#[utoipa::path(
    post,
    operation_id = "import_backup",
    path = "/v1/accounts/{account_id}/backup/import",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    responses(
        (status = 200, description = "What was imported, and the coverage afterwards. Check `failed`: a partial import is still a 200", body = ApiResponse<BackupImportDto>),
        (status = 404, description = "No such account", body = ErrorResponse),
        (status = 409, description = "Account is not active", body = ErrorResponse),
        (status = 500, description = "Internal storage or service failure", body = ErrorResponse),
        (status = 502, description = "The homeserver did not answer for the current backup version", body = ErrorResponse),
        (status = 503, description = "Another check or import is running, the account is busy, or the import was interrupted", body = ErrorResponse),
    ),
    tag = "accounts",
)]
pub async fn import(
    State(lifecycle): State<Arc<dyn AccountLifecycle>>,
    Path(account_id): Path<Uuid>,
) -> Result<ApiResponse<BackupImportDto>, ApiError> {
    let import = lifecycle
        .import_backup(account_id)
        .await
        .map_err(read_error)?;
    Ok(ApiResponse::new(import.into()))
}
