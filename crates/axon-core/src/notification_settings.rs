//! Wire-neutral notification-setting types (ADR 0145 § 1), shared by
//! `axon-api`'s `NotificationSettingsSender` port and `axon-sync`'s gateway.
//! Like [`power_levels`](crate::power_levels), they live in this lowest crate
//! so the two sibling crates share one type without depending on each other.
//!
//! Every value here is a reading of the account's Matrix push rules, which
//! matrix-sdk's `NotificationSettings` maps onto room modes. The homeserver's
//! `m.push_rules` is the source of truth; Axon only caches each room's modes
//! for the room list ([`RoomListNotification`]).

/// How a room notifies, as matrix-sdk's `RoomNotificationMode` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomNotificationMode {
    /// Every message notifies.
    AllMessages,
    /// Only mentions and keyword matches notify.
    MentionsAndKeywordsOnly,
    /// Nothing notifies.
    Mute,
}

/// A mode a room can be set to: one of its own, or the account default for
/// its kind of room. Setting [`Default`](Self::Default) deletes the room's
/// user-defined rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomNotificationSetting {
    /// No rule of the room's own: the account default for its kind applies.
    Default,
    /// A rule of the room's own.
    Mode(RoomNotificationMode),
}

/// A room's notification setting and the mode it produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomNotificationState {
    /// The room's own setting, or [`RoomNotificationSetting::Default`].
    pub setting: RoomNotificationSetting,
    /// The mode in force: the room's own, or else the account default for
    /// the room's kind (group or one-to-one, encrypted or not).
    pub effective: RoomNotificationMode,
}

/// A room's notification modes as the room list shows them. Unlike
/// [`RoomNotificationState`], which may ask the homeserver whether the room is
/// encrypted, this is computed from local state alone for every joined room,
/// so the mode in force can be unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomListNotification {
    /// The room's own setting, or [`RoomNotificationSetting::Default`].
    pub setting: RoomNotificationSetting,
    /// The mode in force. `None` only for a room on `Default` whose
    /// encryption is not known yet, when the account's defaults for encrypted
    /// and unencrypted rooms differ.
    pub effective: Option<RoomNotificationMode>,
}

/// A mode an account default can hold. matrix-sdk stores a default as the
/// actions of one predefined `underride` rule, so mute cannot be stored:
/// `set_default_room_notification_mode` would write it as mentions and
/// keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultNotificationMode {
    AllMessages,
    MentionsAndKeywordsOnly,
}

impl From<DefaultNotificationMode> for RoomNotificationMode {
    fn from(mode: DefaultNotificationMode) -> Self {
        match mode {
            DefaultNotificationMode::AllMessages => RoomNotificationMode::AllMessages,
            DefaultNotificationMode::MentionsAndKeywordsOnly => {
                RoomNotificationMode::MentionsAndKeywordsOnly
            }
        }
    }
}

/// The kind of room an account default applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomKind {
    /// A room with exactly two active members, as matrix-sdk counts them.
    pub one_to_one: bool,
    pub encrypted: bool,
}

impl RoomKind {
    /// Every kind, in the order the wire shape lists them.
    pub const ALL: [RoomKind; 4] = [
        RoomKind {
            one_to_one: false,
            encrypted: true,
        },
        RoomKind {
            one_to_one: false,
            encrypted: false,
        },
        RoomKind {
            one_to_one: true,
            encrypted: true,
        },
        RoomKind {
            one_to_one: true,
            encrypted: false,
        },
    ];
}

/// The account's default mode for each kind of room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationDefaults {
    pub group_encrypted: DefaultNotificationMode,
    pub group_unencrypted: DefaultNotificationMode,
    pub one_to_one_encrypted: DefaultNotificationMode,
    pub one_to_one_unencrypted: DefaultNotificationMode,
}

impl NotificationDefaults {
    /// Every kind defaulting to `mode`.
    pub fn uniform(mode: DefaultNotificationMode) -> Self {
        Self {
            group_encrypted: mode,
            group_unencrypted: mode,
            one_to_one_encrypted: mode,
            one_to_one_unencrypted: mode,
        }
    }

    /// The default for `kind`.
    pub fn get(&self, kind: RoomKind) -> DefaultNotificationMode {
        *self.slot(kind)
    }

    /// Set the default for `kind`.
    pub fn set(&mut self, kind: RoomKind, mode: DefaultNotificationMode) {
        *self.slot_mut(kind) = mode;
    }

    fn slot(&self, kind: RoomKind) -> &DefaultNotificationMode {
        match (kind.one_to_one, kind.encrypted) {
            (false, true) => &self.group_encrypted,
            (false, false) => &self.group_unencrypted,
            (true, true) => &self.one_to_one_encrypted,
            (true, false) => &self.one_to_one_unencrypted,
        }
    }

    fn slot_mut(&mut self, kind: RoomKind) -> &mut DefaultNotificationMode {
        match (kind.one_to_one, kind.encrypted) {
            (false, true) => &mut self.group_encrypted,
            (false, false) => &mut self.group_unencrypted,
            (true, true) => &mut self.one_to_one_encrypted,
            (true, false) => &mut self.one_to_one_unencrypted,
        }
    }
}

/// A change to the account defaults. An absent field keeps its default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NotificationDefaultsChange {
    pub group_encrypted: Option<DefaultNotificationMode>,
    pub group_unencrypted: Option<DefaultNotificationMode>,
    pub one_to_one_encrypted: Option<DefaultNotificationMode>,
    pub one_to_one_unencrypted: Option<DefaultNotificationMode>,
}

impl NotificationDefaultsChange {
    /// The requested mode for `kind`, if any.
    pub fn get(&self, kind: RoomKind) -> Option<DefaultNotificationMode> {
        match (kind.one_to_one, kind.encrypted) {
            (false, true) => self.group_encrypted,
            (false, false) => self.group_unencrypted,
            (true, true) => self.one_to_one_encrypted,
            (true, false) => self.one_to_one_unencrypted,
        }
    }
}

/// The account's notification settings (ADR 0145 § 1). Phase 3 adds the
/// thread default and the auto-watch setting beside `defaults`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountNotificationSettings {
    pub defaults: NotificationDefaults,
    /// Nothing notifies, whatever the defaults and the room modes say: the
    /// `.m.rule.master` push rule is enabled.
    pub all_disabled: bool,
}

/// A change to the account's notification settings. An absent field keeps
/// its value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountNotificationSettingsChange {
    pub defaults: NotificationDefaultsChange,
    pub all_disabled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_changes_agree_on_every_kind() {
        let defaults = NotificationDefaults {
            group_encrypted: DefaultNotificationMode::AllMessages,
            group_unencrypted: DefaultNotificationMode::MentionsAndKeywordsOnly,
            one_to_one_encrypted: DefaultNotificationMode::MentionsAndKeywordsOnly,
            one_to_one_unencrypted: DefaultNotificationMode::AllMessages,
        };
        let change = NotificationDefaultsChange {
            group_encrypted: Some(defaults.group_encrypted),
            group_unencrypted: Some(defaults.group_unencrypted),
            one_to_one_encrypted: Some(defaults.one_to_one_encrypted),
            one_to_one_unencrypted: Some(defaults.one_to_one_unencrypted),
        };
        for kind in RoomKind::ALL {
            assert_eq!(change.get(kind), Some(defaults.get(kind)), "{kind:?}");
        }
        let distinct: std::collections::HashSet<_> = RoomKind::ALL.into_iter().collect();
        assert_eq!(distinct.len(), 4);
    }

    #[test]
    fn set_touches_only_its_kind() {
        for kind in RoomKind::ALL {
            let mut defaults = NotificationDefaults::uniform(DefaultNotificationMode::AllMessages);
            defaults.set(kind, DefaultNotificationMode::MentionsAndKeywordsOnly);
            for other in RoomKind::ALL {
                let expected = if other == kind {
                    DefaultNotificationMode::MentionsAndKeywordsOnly
                } else {
                    DefaultNotificationMode::AllMessages
                };
                assert_eq!(
                    defaults.get(other),
                    expected,
                    "set {kind:?}, read {other:?}"
                );
            }
        }
    }
}
