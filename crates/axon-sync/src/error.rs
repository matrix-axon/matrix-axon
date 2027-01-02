//! Sync-engine errors.

use thiserror::Error;
use uuid::Uuid;

/// Errors raised by the message gateway (the `SdkGateway` send path) and the
/// client manager that backs it. Wire-neutral: the API layer's composition-root
/// adapter (`axon-server`) maps these onto its own `MessageSender` error so
/// `axon-api` never depends on this crate. Variants are chosen to map cleanly to
/// HTTP status: unknown account / room → 404, not-yet-connected → 503, bad input
/// → 400, an upstream homeserver failure → 502, no answer in time → 504.
#[derive(Debug, Error)]
pub enum GatewayError {
    /// The event never left Axon or the homeserver explicitly rejected it.
    #[error(transparent)]
    SendRejected(Box<Self>),
    #[error("homeserver rate limited the send")]
    SendRateLimited(Option<std::time::Duration>),
    #[error("message exceeds the event size budget")]
    EventTooLarge,
    /// An edit kept a link preview the message no longer has, because another
    /// device's edit removed it (ADR 0132 section 8). Nothing was sent.
    #[error("the message's link previews changed since this edit began")]
    PreviewsChanged,
    /// A push-rule write was made and answered, but sync kept replacing the
    /// account's rules before it could be read back (ADR 0145 § 1). The write
    /// may have landed, and Axon cannot say which setting the homeserver now
    /// holds.
    #[error("the account's push rules changed during the write")]
    PushRulesChanged,
    /// No account row exists for this id.
    #[error("no such account: {0}")]
    UnknownAccount(Uuid),

    /// The account row exists but is not `active` (it is deactivated or being
    /// deleted), so it will not connect or send. Not retryable without a login
    /// to reactivate it (ADR 0022).
    #[error("account not active: {0}")]
    AccountNotActive(Uuid),

    /// The account exists but could not be brought online (homeserver
    /// unreachable, auth/restore failed, store error). Transient — retryable.
    #[error("account not connected: {0}")]
    NotConnected(String),

    /// The addressed room is unknown to this account's client (not joined yet).
    #[error("room not found: {0}")]
    RoomNotFound(String),

    /// The room has no image pack with the addressed state key, or it was
    /// cleared.
    #[error("no such image pack in room {0}")]
    ImagePackNotFound(String),

    /// A change to an image pack was refused before anything was written
    /// (ADR 0156 section 5).
    #[error(transparent)]
    ImagePack(#[from] axon_core::image_pack::edit::PackError),

    /// The account is in the room, but neither matrix-sdk nor Axon holds an
    /// event of it, so there is nothing for a read receipt to name (ADR 0153).
    #[error("no events held for room: {0}")]
    NoEvents(String),

    /// The addressed media object no longer exists on the homeserver.
    #[error("media not found: {0}")]
    MediaNotFound(String),

    /// The operation isn't permitted: an attempt to edit a message the account
    /// didn't author, or a homeserver `M_FORBIDDEN` (e.g. redacting without the
    /// required power level).
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A malformed parameter (e.g. an unparseable room or event id).
    #[error("invalid request: {0}")]
    Invalid(String),

    /// The homeserver rejected or failed the operation.
    #[error("upstream homeserver error: {0}")]
    Upstream(String),

    /// The homeserver failed the operation the way an overloaded one does: a
    /// 5xx, a 429 or a transport error. A `502` like
    /// [`Upstream`](Self::Upstream), kept apart so an interactive call's
    /// failure can slow axon's background requests (ADR 0122 decision 1).
    #[error("upstream homeserver error: {0}")]
    Overloaded(String),

    /// The homeserver, or a proxy in front of it, refused a media upload as
    /// too large (`413`). A `502` like [`Upstream`](Self::Upstream) at the API
    /// boundary; kept apart so the send path can look up the homeserver's
    /// upload limit again (ADR 0143 section 6).
    #[error("homeserver refused the upload as too large: {0}")]
    UploadTooLarge(String),

    /// The SDK's own request timeout ran out before the homeserver answered.
    /// Deliberately *not* [`Upstream`](Self::Upstream), for the reason the
    /// adapter's outer deadline is a `504` (ADR 0121 decision 5): giving up
    /// ends Axon's wait, not the homeserver's work, so the call may still
    /// take effect.
    #[error("homeserver did not answer in time: {0}")]
    Timeout(String),

    /// A read of Axon's own state failed on an account that is connected.
    /// Deliberately *not* [`NotConnected`](Self::NotConnected), which
    /// `From<SyncError>` would make of a store error. The text can carry SQL
    /// detail, so it is for the log and never for a client.
    #[error("internal error: {0}")]
    Internal(String),

    /// An encrypted attachment was downloaded intact but could not be
    /// decrypted: the ciphertext failed its `hashes.sha256` check, or the
    /// `content.file` descriptor was malformed (bad base64, missing hash,
    /// unknown `v`).
    ///
    /// Deliberately *not* [`Upstream`](Self::Upstream). The homeserver did its
    /// job and returned the bytes; the failure is local and terminal, so a
    /// caller that retries an `Upstream` error should not retry this one. It
    /// used to be folded in, which made a genuine decryption failure
    /// indistinguishable from a homeserver outage at the API boundary
    /// (issue #359).
    #[error("media could not be decrypted: {0}")]
    Undecryptable(String),

    /// The SDK refused to encrypt a send because the account excludes
    /// insecure devices and a trust requirement failed (ADR 0136 decision 7).
    /// Nothing reached the homeserver: the refusal happens while collecting
    /// the room key's recipients, before the event is sent.
    #[error("send refused by insecure device exclusion: {}", .0.code())]
    TrustRefused(axon_core::insecure_devices::SendTrustRefusal),
}

impl From<SyncError> for GatewayError {
    /// A failure to build/authenticate a client surfaces as "not connected" —
    /// it's the transient, retryable class from the caller's perspective.
    fn from(err: SyncError) -> Self {
        GatewayError::NotConnected(err.to_string())
    }
}

impl From<GatewayError> for SyncError {
    /// The supervisor drives connects through the manager but reports failures as
    /// plain sync errors so its backoff/restart logic is unchanged.
    fn from(err: GatewayError) -> Self {
        SyncError::Sdk(err.to_string())
    }
}

/// Errors raised by the sync engine.
#[derive(Debug, Error)]
pub enum SyncError {
    /// An error surfaced by matrix-rust-sdk (login, restore, client build, or
    /// the running sync service). The SDK's own error type is large and not
    /// `'static`-friendly to carry around, so we keep its string form.
    #[error("matrix sdk error: {0}")]
    Sdk(String),

    /// The homeserver exposes neither Matrix OAuth authentication-metadata
    /// endpoint, so QR login is unavailable rather than transiently failing.
    #[error("homeserver does not advertise Matrix OAuth authentication")]
    MatrixOAuthUnavailable,

    /// Operator-controlled Matrix OAuth configuration is invalid. This stays
    /// distinct from an upstream failure so QR acquisition reports the fault as
    /// local without exposing the invalid value.
    #[error("invalid Matrix OAuth configuration")]
    MatrixOAuthConfiguration,

    /// Axon's persisted OAuth registration state is invalid or cannot be used.
    /// The presentation-safe message deliberately excludes the stored value.
    #[error("invalid local Matrix OAuth registration state")]
    MatrixOAuthLocalState,

    /// A login was rejected by the homeserver because the credentials were wrong
    /// (an `M_FORBIDDEN` / `M_UNAUTHORIZED` from the login call), as opposed to a
    /// transient connection failure. Lets the lifecycle layer return `401` rather
    /// than a generic upstream error.
    #[error("authentication failed: {0}")]
    AuthFailed(String),

    /// A storage-layer error while provisioning accounts or persisting tokens.
    #[error("store error: {0}")]
    Store(#[from] axon_store::StoreError),

    /// An account exists but `sync.store_key` is absent, so there is no key to
    /// encrypt the access token at rest or to passphrase the SDK store.
    #[error("sync.store_key is required once an account exists")]
    MissingStoreKey,

    /// A token-restore was attempted for an account with no stored `device_id`
    /// (the id the token belongs to).
    #[error("account {0}: a device_id is required to restore a session")]
    MissingDeviceId(String),

    /// No stored session exists for an account, so it cannot authenticate. Every
    /// account is minted with a session already persisted (by `login` or
    /// `import_token`), so this indicates a row created some other way.
    #[error("account {0}: no stored session")]
    NoCredential(String),

    /// The homeserver ended the account's session and confirmed it when asked
    /// again. Only signing in again fixes this (ADR 0154).
    #[error("the homeserver ended the account's session")]
    SessionRejected,
}

impl From<SyncError> for axon_core::Error {
    fn from(err: SyncError) -> Self {
        axon_core::Error::Sync(err.to_string())
    }
}

/// Shorthand for turning an SDK error into [`SyncError::Sdk`].
pub(crate) fn sdk_err(err: impl std::fmt::Display) -> SyncError {
    SyncError::Sdk(err.to_string())
}
