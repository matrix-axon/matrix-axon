//! Account-scoped MSC4153 impact shared by the sync engine and API.

/// An encrypted room with known devices that are not cross-signed.
#[derive(Debug, PartialEq, Eq)]
pub struct InsecureDeviceRoom {
    pub room_id: String,
    pub member_user_ids: Vec<String>,
}

/// The affected rooms and an acknowledgement bound to this account and list.
#[derive(Debug, PartialEq, Eq)]
pub struct InsecureDeviceImpact {
    pub rooms: Vec<InsecureDeviceRoom>,
    pub acknowledgement_token: String,
}

/// Why the SDK refused to encrypt a send while the account excludes insecure
/// devices (ADR 0136 decision 7). Each one is a `409` with a stable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendTrustRefusal {
    /// The account has no cross-signing identity.
    CrossSigningNotSetUp,
    /// Axon's own device is not cross-signed by the account's identity, or
    /// that identity is not verified locally.
    OwnDeviceNotCrossSigned,
    /// Users the account had verified now have a different identity. Sorted
    /// and deduplicated.
    VerifiedUserChangedIdentity(Vec<String>),
}

impl SendTrustRefusal {
    /// The stable wire code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::CrossSigningNotSetUp => "cross_signing_not_set_up",
            Self::OwnDeviceNotCrossSigned => "own_device_not_cross_signed",
            Self::VerifiedUserChangedIdentity(_) => "verified_user_changed_identity",
        }
    }

    /// The users whose identity changed; empty for the other two refusals.
    pub fn user_ids(&self) -> &[String] {
        match self {
            Self::VerifiedUserChangedIdentity(users) => users,
            Self::CrossSigningNotSetUp | Self::OwnDeviceNotCrossSigned => &[],
        }
    }
}
