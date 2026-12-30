//! Account-scoped encryption recovery commands shared by the server ports.

use uuid::Uuid;

/// One action in the setup or reset flow. Secret-bearing values have no Debug representation.
pub enum EncryptionRecoveryCommand {
    Setup,
    PrepareReset {
        /// The backup coverage report the user acted on. The reset is refused
        /// if the backups no longer match it.
        backup_revision: Option<String>,
    },
    ConfirmReset(Uuid),
    Authenticate {
        flow_id: Uuid,
        password: Option<String>,
    },
    Cancel(Uuid),
}

/// The result of the action. A completed recovery key is returned only once.
pub enum EncryptionRecoveryResult {
    ConfirmReset { flow_id: Uuid },
    Password { flow_id: Uuid },
    OAuth { flow_id: Uuid, approval_url: String },
    Complete { recovery_key: String },
    Cancelled,
}

/// Secret-free failure categories for the recovery API.
#[derive(Debug)]
pub enum EncryptionRecoveryError {
    AccountNotFound,
    AccountInactive,
    AccountBusy,
    FlowNotFound,
    FlowInProgress {
        retry_after: u32,
    },
    WrongStep,
    SecretStorageExists,
    UnavailableIdentity,
    IdentityChanged,
    ResetIncomplete,
    BackupUnavailable,
    /// The backups no longer match the coverage report the reset was tied to.
    BackupChanged,
    /// Whether they still match could not be read. Nothing was reset.
    BackupCheckFailed,
    UnsupportedAuthentication,
    AuthenticationFailed,
    /// No browser approval arrived for this account. Nothing was changed.
    ApprovalNotReceived,
    Upstream,
    Internal,
}
