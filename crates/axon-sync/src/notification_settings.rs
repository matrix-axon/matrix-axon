//! Room notification modes, account defaults and keywords (ADR 0145 § 1).
//!
//! Every setting here is a Matrix push rule, read and written through
//! matrix-sdk's `NotificationSettings`, so Axon and Element read and write the
//! same rule shapes and Axon never edits `m.push_rules` by hand for a mode.
//! Badges, toasts and push need nothing from this module: they already follow
//! the rules through the SDK's push-action counts (ADR 0070, ADR 0113).
//!
//! # One push-rule view per client
//!
//! `Client::notification_settings()` builds a fresh view each call, from the
//! push rules in the local state store. A view applies its own writes to its
//! in-memory rules at once, but another view only sees them when sync echoes
//! the new `m.push_rules`. Two views would therefore disagree for a moment
//! after every write, and `set_room_notification_mode` skips a write its view
//! thinks is already in place, so a stale view can drop a write outright.
//!
//! So each installed client gets one view, built on first use and shared by
//! the gateway's requests and the client's sync run:
//! [`SharedNotificationSettings`], held in the client manager's slot beside
//! the client. The view holds a clone of its client, so it leaves the slot
//! with the client and never keeps a retired client alive.
//!
//! # Writes
//!
//! One view does not make a write atomic. matrix-sdk 0.21.0 builds each write
//! from a snapshot of the view's rules (what to delete, and whether the write
//! is needed at all), awaits the homeserver, and only then applies the
//! commands to whatever the view holds. Two overlapping writes would each
//! leave out the other's new rule, so a room could keep both a mute rule and
//! an all-messages rule, and read as muted. So every write goes through the
//! view's write lock, held across the write and its read-back; the write
//! functions here take the [`SharedNotificationSettings`] itself, so none
//! can skip it.
//!
//! The lock cannot cover the SDK's sync handler, which replaces the view's
//! rules outright whenever sync delivers `m.push_rules`, possibly from a
//! response older than the write. So a write is checked against the view
//! afterwards. If the rules no longer show it, it is made again against the
//! replaced rules, up to [`WRITE_ATTEMPTS`] times, and then refused as
//! [`GatewayError::PushRulesChanged`] rather than answered with a mode the
//! homeserver may not have.
//!
//! matrix-sdk signals a change to the rules only when sync delivers them, so
//! each write also signals [`SharedNotificationSettings::written`] when it
//! ends. The room list's copy of the modes
//! ([`room_modes`](crate::room_modes)) then follows at once instead of
//! waiting for the echo.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use axon_core::{
    AccountNotificationSettings, AccountNotificationSettingsChange, DefaultNotificationMode,
    KeywordChange, NewKeyword, NotificationDefaults, RoomKind, RoomNotificationMode,
    RoomNotificationSetting, RoomNotificationState, MAX_KEYWORDS,
};
use matrix_sdk::notification_settings::{
    IsEncrypted, IsOneToOne, NotificationSettings, RoomNotificationMode as SdkMode,
};
use matrix_sdk::ruma::push::{PatternedPushRule, PredefinedOverrideRuleId, RuleKind};
use matrix_sdk::{Client, NotificationSettingsError, Room, RoomState};
use tokio::sync::{Mutex as AsyncMutex, Notify, OnceCell};

use crate::error::GatewayError;

/// How many times a write is made before a sync echo that keeps replacing
/// the rules under it is reported as [`GatewayError::PushRulesChanged`].
pub(crate) const WRITE_ATTEMPTS: u32 = 3;

/// One installed client's push-rule view, built on first use, and the lock
/// its writes take. Clones share both.
#[derive(Clone, Default)]
pub(crate) struct SharedNotificationSettings(Arc<Shared>);

#[derive(Default)]
struct Shared {
    view: OnceCell<NotificationSettings>,
    /// Held across each write and its read-back. See the module docs.
    writes: AsyncMutex<()>,
    written: Arc<Notify>,
}

impl SharedNotificationSettings {
    /// The view, built from `client` the first time. `client` must be the
    /// client this cell was installed beside.
    pub(crate) async fn get(&self, client: &Client) -> NotificationSettings {
        self.0
            .view
            .get_or_init(|| client.notification_settings())
            .await
            .clone()
    }

    /// Signaled when a write through this view ends, whether or not it
    /// succeeded: an error can follow a write that changed the rules. One
    /// signal is kept for a listener that is not waiting yet.
    pub(crate) fn written(&self) -> Arc<Notify> {
        self.0.written.clone()
    }
}

impl std::fmt::Debug for SharedNotificationSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedNotificationSettings")
            .field("built", &self.0.view.initialized())
            .finish()
    }
}

/// Make `write` until `landed` confirms it, up to [`WRITE_ATTEMPTS`] times.
/// A write error ends the loop at once. `landed` reads the view after each
/// write; it is false only when sync replaced the rules in between.
async fn write_until_landed<W, WF, L, LF>(
    what: &'static str,
    mut write: W,
    mut landed: L,
) -> Result<(), GatewayError>
where
    W: FnMut() -> WF,
    WF: Future<Output = Result<(), GatewayError>>,
    L: FnMut() -> LF,
    LF: Future<Output = bool>,
{
    for attempt in 1..=WRITE_ATTEMPTS {
        write().await?;
        if landed().await {
            return Ok(());
        }
        tracing::debug!(
            target: "axon_sync::notification_settings",
            what,
            attempt,
            "sync replaced the push rules during a write; the view no longer shows it"
        );
    }
    tracing::warn!(
        target: "axon_sync::notification_settings",
        what,
        attempts = WRITE_ATTEMPTS,
        "push rules kept changing under a write; refusing rather than answer a stale mode"
    );
    Err(GatewayError::PushRulesChanged)
}

fn from_sdk(mode: SdkMode) -> RoomNotificationMode {
    match mode {
        SdkMode::AllMessages => RoomNotificationMode::AllMessages,
        SdkMode::MentionsAndKeywordsOnly => RoomNotificationMode::MentionsAndKeywordsOnly,
        SdkMode::Mute => RoomNotificationMode::Mute,
    }
}

fn to_sdk(mode: RoomNotificationMode) -> SdkMode {
    match mode {
        RoomNotificationMode::AllMessages => SdkMode::AllMessages,
        RoomNotificationMode::MentionsAndKeywordsOnly => SdkMode::MentionsAndKeywordsOnly,
        RoomNotificationMode::Mute => SdkMode::Mute,
    }
}

/// A default as the SDK reports it. `get_default_room_notification_mode`
/// answers all messages when the kind's `underride` rule notifies and
/// mentions and keywords otherwise, so it never answers mute; a mute here
/// would mean the SDK changed, and it reads as the rule's real effect, which
/// is that ordinary messages do not notify.
fn default_from_sdk(mode: SdkMode) -> DefaultNotificationMode {
    match mode {
        SdkMode::AllMessages => DefaultNotificationMode::AllMessages,
        SdkMode::MentionsAndKeywordsOnly | SdkMode::Mute => {
            DefaultNotificationMode::MentionsAndKeywordsOnly
        }
    }
}

/// The mode in force for a room with `setting` whose kind defaults to
/// `default`.
fn effective(
    setting: RoomNotificationSetting,
    default: DefaultNotificationMode,
) -> RoomNotificationMode {
    match setting {
        RoomNotificationSetting::Mode(mode) => mode,
        RoomNotificationSetting::Default => default.into(),
    }
}

fn map_settings_err(err: NotificationSettingsError) -> GatewayError {
    // The SDK logs the homeserver's error and returns only which write
    // failed, so there is nothing finer to map.
    GatewayError::Upstream(format!("push rules: {err}"))
}

/// As [`map_settings_err`], for a write to a keyword's rule, whose id is the
/// keyword. The SDK names a rule it cannot find, so that error is replaced: it
/// means sync took the rule away between choosing it and writing it.
fn map_keyword_err(err: NotificationSettingsError) -> GatewayError {
    if err.is_rule_not_found() {
        return GatewayError::PushRulesChanged;
    }
    map_settings_err(err)
}

/// Notification settings are kept for joined rooms only, as matrix-sdk's own
/// `Room::notification_mode` does: an invite has no messages to notify for
/// yet, and a left room's rules are housekeeping.
pub(crate) fn ensure_joined(room: &Room) -> Result<(), GatewayError> {
    match room.state() {
        RoomState::Joined => Ok(()),
        state => Err(GatewayError::Invalid(format!(
            "notification settings are for joined rooms; this room is {state:?}"
        ))),
    }
}

/// Whether `room` takes the one-to-one defaults, as matrix-sdk's
/// `Room::notification_mode` decides it: exactly two active members.
pub(crate) fn is_one_to_one(room: &Room) -> bool {
    room.active_members_count() == 2
}

/// Which account default applies to `room`. An encryption state not yet known is asked of the homeserver.
async fn room_kind(room: &Room) -> Result<RoomKind, GatewayError> {
    let state = room.encryption_state();
    let encrypted = if state.is_unknown() {
        room.latest_encryption_state()
            .await
            .map_err(crate::gateway::map_sdk_err)?
            .is_encrypted()
    } else {
        state.is_encrypted()
    };
    Ok(RoomKind {
        one_to_one: is_one_to_one(room),
        encrypted,
    })
}

async fn default_for(settings: &NotificationSettings, kind: RoomKind) -> DefaultNotificationMode {
    default_from_sdk(
        settings
            .get_default_room_notification_mode(
                IsEncrypted::from(kind.encrypted),
                IsOneToOne::from(kind.one_to_one),
            )
            .await,
    )
}

/// `room`'s own setting, as the view's rules show it.
pub(crate) async fn room_setting(
    settings: &NotificationSettings,
    room: &Room,
) -> RoomNotificationSetting {
    match settings
        .get_user_defined_room_notification_mode(room.room_id())
        .await
    {
        Some(mode) => RoomNotificationSetting::Mode(from_sdk(mode)),
        None => RoomNotificationSetting::Default,
    }
}

/// The state of a room whose setting is `setting`. The room's kind, and so
/// possibly an encryption lookup, is needed only for a room on
/// [`Default`](RoomNotificationSetting::Default), as in matrix-sdk's own
/// `Room::notification_mode`; a mode of the room's own answers alone.
async fn state_for(
    settings: &NotificationSettings,
    room: &Room,
    setting: RoomNotificationSetting,
) -> Result<RoomNotificationState, GatewayError> {
    let effective = match setting {
        RoomNotificationSetting::Mode(mode) => mode,
        RoomNotificationSetting::Default => {
            effective(setting, default_for(settings, room_kind(room).await?).await)
        }
    };
    Ok(RoomNotificationState { setting, effective })
}

/// `room`'s setting and the mode it produces.
pub(crate) async fn room_state(
    settings: &NotificationSettings,
    room: &Room,
) -> Result<RoomNotificationState, GatewayError> {
    state_for(settings, room, room_setting(settings, room).await).await
}

/// Give `room` `setting` and return the room's state after the write.
/// [`Default`](RoomNotificationSetting::Default) deletes the room's
/// user-defined rules; a mode replaces them with the one rule the SDK writes
/// for it. Both are no-ops when the view already shows `setting`.
///
/// Once the write has landed, a failure to resolve the room's kind for a room
/// on `default` is still an error: the write stands, and a later read shows
/// it.
pub(crate) async fn set_room(
    shared: &SharedNotificationSettings,
    room: &Room,
    setting: RoomNotificationSetting,
) -> Result<RoomNotificationState, GatewayError> {
    let settings = shared.get(&room.client()).await;
    let _writes = shared.0.writes.lock().await;
    let written = write_until_landed(
        "room notification mode",
        || {
            let settings = settings.clone();
            let room_id = room.room_id().to_owned();
            async move {
                match setting {
                    RoomNotificationSetting::Default => {
                        settings.delete_user_defined_room_rules(&room_id).await
                    }
                    RoomNotificationSetting::Mode(mode) => {
                        settings
                            .set_room_notification_mode(&room_id, to_sdk(mode))
                            .await
                    }
                }
                .map_err(map_settings_err)
            }
        },
        || {
            let settings = settings.clone();
            let room = room.clone();
            async move { room_setting(&settings, &room).await == setting }
        },
    )
    .await;
    shared.0.written.notify_one();
    written?;
    state_for(&settings, room, setting)
        .await
        .inspect_err(|err| {
            tracing::warn!(
                target: "axon_sync::notification_settings",
                room_id = %room.room_id(),
                error = %err,
                "room set to the account default, but its kind could not be read"
            );
        })
}

/// The account's notification settings, through `client`'s shared view.
pub(crate) async fn account_settings(
    shared: &SharedNotificationSettings,
    client: &Client,
) -> AccountNotificationSettings {
    account(&shared.get(client).await).await
}

/// The account's notification settings.
pub(crate) async fn account(settings: &NotificationSettings) -> AccountNotificationSettings {
    let mut defaults = NotificationDefaults::uniform(DefaultNotificationMode::AllMessages);
    for kind in RoomKind::ALL {
        defaults.set(kind, default_for(settings, kind).await);
    }
    AccountNotificationSettings {
        defaults,
        all_disabled: all_disabled(settings).await,
        keywords: keywords(settings).await,
    }
}

/// The `content` rules the user or a client added, enabled or not.
async fn keyword_rules(settings: &NotificationSettings) -> Vec<PatternedPushRule> {
    let rules = settings.ruleset().await.content;
    rules.into_iter().filter(|rule| !rule.default).collect()
}

fn notifies(rule: &PatternedPushRule) -> bool {
    rule.actions.iter().any(|action| action.should_notify())
}

/// The keywords that notify, in alphabetical order whatever the order of their
/// rules, which differs between a rule just written and one sync delivered.
/// A rule another client disabled, or made without a `notify` action, is left
/// out. So is one behind an enabled rule for the same keyword that does not
/// notify: the first rule that matches a message decides.
async fn keywords(settings: &NotificationSettings) -> Vec<String> {
    let mut decided = HashMap::new();
    let mut keywords: Vec<String> = keyword_rules(settings)
        .await
        .into_iter()
        .filter(|rule| rule.enabled)
        .filter(|rule| {
            let notifies = notifies(rule);
            *decided
                .entry(rule.pattern.to_lowercase())
                .or_insert(notifies)
                && notifies
        })
        .map(|rule| rule.pattern)
        .collect();
    keywords.sort_by_cached_key(|keyword| (keyword.to_lowercase(), keyword.clone()));
    keywords.dedup();
    keywords
}

/// What makes an added keyword notify.
enum AddKeyword {
    /// It does already.
    Nothing,
    /// Enable this rule, which another client disabled.
    Enable(PatternedPushRule),
    /// Write a new rule, once the rules for these patterns are gone. They are
    /// the same keyword, but do not notify.
    Write { replacing: Vec<String> },
}

/// How to add `added` to an account with these [`keyword_rules`]. The SDK
/// compares patterns exactly and looks at neither the actions nor the id a new
/// rule would take, so this decides instead of its `add_keyword`.
///
/// A new rule's id is the keyword. Refused when another client gave that id to
/// a rule for a different keyword, which the write would replace.
fn plan_add(rules: &[PatternedPushRule], added: &NewKeyword) -> Result<AddKeyword, GatewayError> {
    let same: Vec<_> = rules
        .iter()
        .filter(|rule| added.is_same_as(&rule.pattern))
        .collect();
    // The first enabled rule decides whether a message with it notifies.
    match same.iter().find(|rule| rule.enabled) {
        Some(rule) if notifies(rule) => return Ok(AddKeyword::Nothing),
        Some(_) => {}
        None => {
            if let Some(rule) = same.iter().find(|rule| notifies(rule)) {
                return Ok(AddKeyword::Enable((*rule).clone()));
            }
        }
    }
    if rules
        .iter()
        .any(|rule| rule.rule_id == added.as_str() && !added.is_same_as(&rule.pattern))
    {
        return Err(GatewayError::Invalid(
            "another Matrix app saved a different keyword under this name; \
             remove or rename it in that app first"
                .to_owned(),
        ));
    }
    let mut replacing: Vec<String> = same.iter().map(|rule| rule.pattern.clone()).collect();
    replacing.sort();
    replacing.dedup();
    Ok(AddKeyword::Write { replacing })
}

async fn add_keyword(
    settings: &NotificationSettings,
    added: &NewKeyword,
) -> Result<(), GatewayError> {
    match plan_add(&keyword_rules(settings).await, added)? {
        AddKeyword::Nothing => Ok(()),
        AddKeyword::Enable(rule) => match settings
            .set_push_rule_enabled(RuleKind::Content, &rule.rule_id, true)
            .await
        {
            // Another client deleted it and sync has not said so yet. Drop it
            // from the view too: the change has not landed then, so the next
            // attempt plans without it.
            Err(err) if err.is_rule_not_found() => settings
                .remove_keyword(&rule.pattern)
                .await
                .map_err(map_keyword_err),
            enabled => enabled.map_err(map_keyword_err),
        },
        AddKeyword::Write { replacing } => {
            for pattern in &replacing {
                settings
                    .remove_keyword(pattern)
                    .await
                    .map_err(map_keyword_err)?;
            }
            settings
                .add_keyword(added.as_str().to_owned())
                .await
                .map_err(map_keyword_err)
        }
    }
}

/// Whether the master rule is enabled. A ruleset without the rule disables
/// nothing.
async fn all_disabled(settings: &NotificationSettings) -> bool {
    settings
        .is_push_rule_enabled(
            RuleKind::Override,
            PredefinedOverrideRuleId::Master.as_str(),
        )
        .await
        .unwrap_or(false)
}

/// Apply `change` to the account's settings and return them as they stand
/// after the write. Only what differs is written. The master rule, a keyword
/// and each kind's default are separate writes, so an error part-way leaves
/// the writes before it in place and returns `Err` with no read-back; the
/// route tells the client to read again. The same holds for
/// [`GatewayError::PushRulesChanged`]: each attempt writes everything the view
/// does not show, so earlier writes may stand.
pub(crate) async fn set_account(
    shared: &SharedNotificationSettings,
    client: &Client,
    change: AccountNotificationSettingsChange,
) -> Result<AccountNotificationSettings, GatewayError> {
    let settings = shared.get(client).await;
    let _writes = shared.0.writes.lock().await;
    let written = write_until_landed(
        "account notification settings",
        || {
            let settings = settings.clone();
            let change = &change;
            async move { write_account(&settings, change).await }
        },
        || {
            let settings = settings.clone();
            let change = &change;
            async move { account_shows(&account(&settings).await, change) }
        },
    )
    .await;
    shared.0.written.notify_one();
    written?;
    Ok(account(&settings).await)
}

/// Whether `current` holds everything `change` names.
fn account_shows(
    current: &AccountNotificationSettings,
    change: &AccountNotificationSettingsChange,
) -> bool {
    let defaults = &current.defaults;
    let master = change
        .all_disabled
        .is_none_or(|disabled| current.all_disabled == disabled);
    let keyword = change
        .keyword
        .as_ref()
        .is_none_or(|keyword| keywords_show(&current.keywords, keyword));
    master
        && keyword
        && RoomKind::ALL.into_iter().all(|kind| {
            change
                .defaults
                .get(kind)
                .is_none_or(|mode| defaults.get(kind) == mode)
        })
}

/// Whether `keywords` already are as `change` asks.
fn keywords_show(keywords: &[String], change: &KeywordChange) -> bool {
    match change {
        KeywordChange::Add(added) => has_keyword(keywords, added),
        KeywordChange::Remove(removed) => !keywords.contains(removed),
    }
}

fn has_keyword(keywords: &[String], keyword: &NewKeyword) -> bool {
    keywords.iter().any(|existing| keyword.is_same_as(existing))
}

/// Refuse a keyword that would take the account past [`MAX_KEYWORDS`]. One it
/// already has adds no rule, so it is not refused.
fn ensure_room_for(keywords: &[String], change: &KeywordChange) -> Result<(), GatewayError> {
    match change {
        KeywordChange::Add(added)
            if keywords.len() >= MAX_KEYWORDS && !has_keyword(keywords, added) =>
        {
            Err(GatewayError::Invalid(format!(
                "this account already has {MAX_KEYWORDS} or more keywords; remove one first"
            )))
        }
        KeywordChange::Add(_) | KeywordChange::Remove(_) => Ok(()),
    }
}

/// Write each setting `change` names that the view does not already hold.
/// What can be refused without asking the homeserver goes first, so a refusal
/// leaves nothing half-applied: a keyword past the limit or one that would
/// replace another, then the master rule, whose write fails at once on a
/// ruleset without one.
async fn write_account(
    settings: &NotificationSettings,
    change: &AccountNotificationSettingsChange,
) -> Result<(), GatewayError> {
    if let Some(change) = &change.keyword {
        ensure_room_for(&keywords(settings).await, change)?;
        if let KeywordChange::Add(added) = change {
            plan_add(&keyword_rules(settings).await, added)?;
        }
    }
    if let Some(disabled) = change.all_disabled {
        if all_disabled(settings).await != disabled {
            settings
                .set_push_rule_enabled(
                    RuleKind::Override,
                    PredefinedOverrideRuleId::Master.as_str(),
                    disabled,
                )
                .await
                .map_err(map_settings_err)?;
        }
    }
    match &change.keyword {
        None => {}
        Some(KeywordChange::Add(added)) => add_keyword(settings, added).await?,
        // Not skipped when the keyword is not listed: a disabled rule for it
        // goes too. The SDK writes nothing when there is no rule at all.
        Some(KeywordChange::Remove(removed)) => settings
            .remove_keyword(removed)
            .await
            .map_err(map_keyword_err)?,
    }
    for kind in RoomKind::ALL {
        let Some(mode) = change.defaults.get(kind) else {
            continue;
        };
        if default_for(settings, kind).await == mode {
            continue;
        }
        settings
            .set_default_room_notification_mode(
                IsEncrypted::from(kind.encrypted),
                IsOneToOne::from(kind.one_to_one),
                to_sdk(mode.into()),
            )
            .await
            .map_err(map_settings_err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_round_trip_through_the_sdk() {
        for mode in [
            RoomNotificationMode::AllMessages,
            RoomNotificationMode::MentionsAndKeywordsOnly,
            RoomNotificationMode::Mute,
        ] {
            assert_eq!(from_sdk(to_sdk(mode)), mode);
        }
    }

    #[test]
    fn a_default_never_reads_as_mute() {
        assert_eq!(
            default_from_sdk(SdkMode::AllMessages),
            DefaultNotificationMode::AllMessages
        );
        assert_eq!(
            default_from_sdk(SdkMode::MentionsAndKeywordsOnly),
            DefaultNotificationMode::MentionsAndKeywordsOnly
        );
        assert_eq!(
            default_from_sdk(SdkMode::Mute),
            DefaultNotificationMode::MentionsAndKeywordsOnly
        );
    }

    #[test]
    fn a_room_of_its_own_ignores_the_default() {
        for default in [
            DefaultNotificationMode::AllMessages,
            DefaultNotificationMode::MentionsAndKeywordsOnly,
        ] {
            assert_eq!(
                effective(
                    RoomNotificationSetting::Mode(RoomNotificationMode::Mute),
                    default
                ),
                RoomNotificationMode::Mute
            );
            assert_eq!(
                effective(RoomNotificationSetting::Default, default),
                default.into()
            );
        }
    }

    #[test]
    fn the_keyword_limit_refuses_only_a_keyword_that_adds_a_rule() {
        let full: Vec<String> = (0..MAX_KEYWORDS).map(|n| format!("Word{n}")).collect();
        let add = |text| KeywordChange::Add(NewKeyword::parse(text).unwrap());

        assert!(ensure_room_for(&full[1..], &add("another")).is_ok());
        assert!(matches!(
            ensure_room_for(&full, &add("another")),
            Err(GatewayError::Invalid(_))
        ));
        assert!(ensure_room_for(&full, &add("word7")).is_ok());
        assert!(ensure_room_for(&full, &KeywordChange::Remove("Word7".to_owned())).is_ok());
    }

    /// Runs [`write_until_landed`] with a write that fails as `fail` says
    /// and a check that confirms from attempt `lands_on` on, returning the
    /// outcome and how many writes were made.
    async fn attempts(lands_on: u32, fail: bool) -> (Result<(), GatewayError>, u32) {
        let writes = std::sync::atomic::AtomicU32::new(0);
        let result = write_until_landed(
            "test",
            || {
                writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if fail {
                        Err(GatewayError::Upstream("push rules: refused".into()))
                    } else {
                        Ok(())
                    }
                }
            },
            || {
                let made = writes.load(std::sync::atomic::Ordering::SeqCst);
                async move { made >= lands_on }
            },
        )
        .await;
        (result, writes.into_inner())
    }

    #[tokio::test]
    async fn a_write_the_view_shows_is_made_once() {
        let (result, writes) = attempts(1, false).await;
        assert!(result.is_ok());
        assert_eq!(writes, 1);
    }

    /// A sync echo replaced the rules after the write applied: the write is
    /// made again against the replaced rules, and the answer reflects it.
    #[tokio::test]
    async fn a_write_sync_replaced_is_made_again() {
        let (result, writes) = attempts(2, false).await;
        assert!(result.is_ok());
        assert_eq!(writes, 2);
    }

    #[tokio::test]
    async fn rules_that_keep_changing_are_a_conflict_not_a_stale_answer() {
        let (result, writes) = attempts(u32::MAX, false).await;
        assert!(
            matches!(result, Err(GatewayError::PushRulesChanged)),
            "{result:?}"
        );
        assert_eq!(writes, WRITE_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_failed_write_is_not_retried() {
        let (result, writes) = attempts(1, true).await;
        assert!(
            matches!(result, Err(GatewayError::Upstream(_))),
            "{result:?}"
        );
        assert_eq!(writes, 1);
    }
}
