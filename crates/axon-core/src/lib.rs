//! Shared types, errors, and configuration for Axon.
//!
//! `axon-core` is the lowest crate in the workspace: it depends on no other
//! `axon-*` crate, so every other crate may depend on it. It owns the typed
//! [`Config`] loader and the top-level [`Error`] enum that downstream crate
//! errors convert into.

pub mod account_actions;
pub mod backup_coverage;
pub mod base_path;
pub mod config;
pub mod edit_preview;
pub mod encryption_recovery;
pub mod error;
pub mod image_pack;
pub mod insecure_devices;
pub mod link_preview;
pub mod live;
pub mod matrix_link;
pub mod media;
pub mod media_attempt;
pub mod member_search;
pub mod message;
pub mod notification_settings;
pub mod poll;
pub mod power_levels;
pub mod preview_generation;
pub mod push;
pub mod room_details;
pub mod room_entry;
pub mod secret;
pub mod utd_reason;

pub use account_actions::{MatrixProfile, PublicRoomSummary, PublicRoomsPage, PublicRoomsQuery};
pub use base_path::{BasePath, BasePathError};
pub use config::{
    AppleOauthConfig, Config, DatabaseConfig, DatabaseTimeouts, GenericOauthProviderConfig,
    MatrixOAuthConfig, MatrixOAuthStaticRegistration, MediaConfig, OauthClientConfig, OauthConfig,
    OauthProvidersConfig, SearchConfig, SyncConfig,
};
pub use error::{ConfigError, Error, Result};
pub use live::{
    AccountDataFrame, AccountStateFrame, DeviceStateFrame, EphemeralFrame, EventDecryptedFrame,
    InviteAddedFrame, InviteRemovedFrame, LiveEvent, LiveFrame, NotificationSettingsFrame,
    OwnIdentityFrame, PollChangedFrame, PreferencesFrame, RoomDetailsFrame, RoomDisplayNameFrame,
    SenderTrustFrame, SyncStateFrame, UnreadCountsFrame, VerificationFrame, VerificationFrameKind,
};
pub use media::{ThumbnailMethod, ThumbnailSpec};
pub use message::{
    AttachmentBody, Formatted, MediaAttachment, MediaSend, MediaSendKind, MediaThumbnail, Relation,
    SendImageMetadata, StagedFile,
};
pub use notification_settings::{
    AccountNotificationSettings, AccountNotificationSettingsChange, DefaultNotificationMode,
    InvalidKeyword, KeywordChange, NewKeyword, NotificationDefaults, NotificationDefaultsChange,
    RoomKind, RoomListNotification, RoomNotificationMode, RoomNotificationSetting,
    RoomNotificationState, MAX_KEYWORDS, MAX_KEYWORD_CHARS,
};
pub use power_levels::{PowerLevelChanges, ResolvedPowerLevels, ResolvedUserLevel};
pub use push::{
    ApnsPushConfig, FcmPushConfig, LoadedApns, LoadedFcm, PushConfig, PushKeySource, PushMaterial,
    ResolvedApns, ResolvedFcm,
};
pub use room_details::{
    IdentityChangeKind, JobActivity, RoomDetailJob, RoomDetailSource, RoomIdentityChange,
};
pub use room_entry::{CreateRoomRequest, RoomPreset};
pub use secret::{generate_opaque_secret, hash_secret};
pub use utd_reason::{UtdReason, UtdReasonKind};

/// Identifies text and sticker send receipts in Matrix transaction IDs.
pub const MESSAGE_SEND_TXN_PREFIX: &str = "axon-message-";
