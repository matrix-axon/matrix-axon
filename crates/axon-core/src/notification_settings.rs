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

/// The most characters a keyword added through Axon may have.
pub const MAX_KEYWORD_CHARS: usize = 100;

/// The most enabled keywords an account may have before Axon refuses to add
/// another. Each is one push rule, and homeservers limit those.
pub const MAX_KEYWORDS: usize = 100;

/// Why a keyword cannot be added. The messages never repeat the keyword:
/// what a person asks to be told about is private, and errors are logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidKeyword {
    #[error("a keyword cannot be empty")]
    Empty,
    #[error("a keyword can have at most {MAX_KEYWORD_CHARS} characters")]
    TooLong,
    #[error("a keyword cannot contain line breaks or other control characters")]
    ControlCharacter,
    #[error("a keyword cannot start with a period")]
    LeadingDot,
    #[error("a keyword cannot contain a slash or a backslash")]
    Slash,
    #[error("a keyword needs more than the wildcards * and ?")]
    OnlyWildcards,
}

/// A keyword that can be added: trimmed, and usable as the id of the
/// `content` push rule matrix-sdk makes for it. Ruma refuses a rule id that
/// starts with a period or has a slash or backslash in it.
///
/// `*` and `?` are wildcards in a `content` rule's pattern and are allowed,
/// but not on their own: `*` would match every message.
#[derive(Clone, PartialEq, Eq)]
pub struct NewKeyword(String);

impl NewKeyword {
    /// Trim `text` and check that it can be a keyword.
    pub fn parse(text: &str) -> Result<Self, InvalidKeyword> {
        let text = text.trim();
        if text.is_empty() {
            return Err(InvalidKeyword::Empty);
        }
        if text.chars().count() > MAX_KEYWORD_CHARS {
            return Err(InvalidKeyword::TooLong);
        }
        if text.chars().any(char::is_control) {
            return Err(InvalidKeyword::ControlCharacter);
        }
        if text.starts_with('.') {
            return Err(InvalidKeyword::LeadingDot);
        }
        if text.contains(['/', '\\']) {
            return Err(InvalidKeyword::Slash);
        }
        if text
            .chars()
            .all(|c| matches!(c, '*' | '?') || c.is_whitespace())
        {
            return Err(InvalidKeyword::OnlyWildcards);
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `keyword` matches the same messages: push rules ignore case.
    pub fn is_same_as(&self, keyword: &str) -> bool {
        self.0.to_lowercase() == keyword.to_lowercase()
    }
}

/// A change to the account's keywords: one at a time, so a client holding a
/// stale list cannot drop a keyword another client added.
#[derive(Clone, PartialEq, Eq)]
pub enum KeywordChange {
    Add(NewKeyword),
    /// Remove the keyword spelled exactly so. Not checked as an added one is:
    /// another client may have made a keyword that Axon would refuse.
    Remove(String),
}

/// Leaves the keyword out, so that logging a change does not record it.
impl std::fmt::Debug for NewKeyword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewKeyword(..)")
    }
}

/// Leaves the keyword out, so that logging a change does not record it.
impl std::fmt::Debug for KeywordChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KeywordChange::Add(_) => "Add(..)",
            KeywordChange::Remove(_) => "Remove(..)",
        })
    }
}

/// The account's notification settings (ADR 0145 § 1). Phase 3 adds the
/// thread default and the auto-watch setting beside `defaults`.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountNotificationSettings {
    pub defaults: NotificationDefaults,
    /// Nothing notifies, whatever the defaults and the room modes say: the
    /// `.m.rule.master` push rule is enabled.
    pub all_disabled: bool,
    /// The keywords that notify, in alphabetical order: the patterns of the
    /// enabled `content` push rules with a `notify` action that the user or a
    /// client added.
    pub keywords: Vec<String>,
}

/// Gives only the number of keywords, so that logging the settings does not
/// record them.
impl std::fmt::Debug for AccountNotificationSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountNotificationSettings")
            .field("defaults", &self.defaults)
            .field("all_disabled", &self.all_disabled)
            .field("keywords", &self.keywords.len())
            .finish()
    }
}

/// A change to the account's notification settings. An absent field keeps
/// its value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountNotificationSettingsChange {
    pub defaults: NotificationDefaultsChange,
    pub all_disabled: Option<bool>,
    pub keyword: Option<KeywordChange>,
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
    fn a_new_keyword_is_trimmed_and_keeps_its_inner_text() {
        for (text, keyword) in [
            ("axon", "axon"),
            ("  release notes \n", "release notes"),
            ("v1.2", "v1.2"),
            ("deploy*", "deploy*"),
            ("Größe", "Größe"),
        ] {
            assert_eq!(NewKeyword::parse(text).unwrap().as_str(), keyword);
        }
        let longest = "é".repeat(MAX_KEYWORD_CHARS);
        assert_eq!(NewKeyword::parse(&longest).unwrap().as_str(), longest);
    }

    #[test]
    fn a_keyword_no_push_rule_can_hold_is_refused() {
        for (text, error) in [
            ("", InvalidKeyword::Empty),
            (" \t\n", InvalidKeyword::Empty),
            ("two\nlines", InvalidKeyword::ControlCharacter),
            (".net", InvalidKeyword::LeadingDot),
            ("  .net", InvalidKeyword::LeadingDot),
            ("and/or", InvalidKeyword::Slash),
            ("back\\slash", InvalidKeyword::Slash),
            ("*", InvalidKeyword::OnlyWildcards),
            ("? *", InvalidKeyword::OnlyWildcards),
        ] {
            assert_eq!(NewKeyword::parse(text), Err(error), "{text:?}");
        }
        assert_eq!(
            NewKeyword::parse(&"a".repeat(MAX_KEYWORD_CHARS + 1)),
            Err(InvalidKeyword::TooLong)
        );
    }

    #[test]
    fn keywords_are_the_same_whatever_their_case() {
        let keyword = NewKeyword::parse("Größe").unwrap();
        assert!(keyword.is_same_as("GRÖßE"));
        assert!(!keyword.is_same_as("Größen"));
    }

    #[test]
    fn nothing_prints_a_keyword() {
        for keyword in [
            KeywordChange::Add(NewKeyword::parse("secret").unwrap()),
            KeywordChange::Remove("secret".to_owned()),
        ] {
            let change = AccountNotificationSettingsChange {
                keyword: Some(keyword),
                ..Default::default()
            };
            assert!(!format!("{change:?}").contains("secret"), "{change:?}");
        }
        assert!(!format!("{:?}", NewKeyword::parse("secret").unwrap()).contains("secret"));
        let settings = AccountNotificationSettings {
            defaults: NotificationDefaults::uniform(DefaultNotificationMode::AllMessages),
            all_disabled: false,
            keywords: vec!["secret".to_owned()],
        };
        assert!(!format!("{settings:?}").contains("secret"), "{settings:?}");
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
