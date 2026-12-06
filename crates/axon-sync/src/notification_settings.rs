//! Room notification modes and account defaults (ADR 0145 § 1).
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
//! One view does not make a write atomic. matrix-sdk 0.20.0 builds each write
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

use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use axon_core::{
    AccountNotificationSettings, AccountNotificationSettingsChange, DefaultNotificationMode,
    LiveFrame, NotificationDefaults, NotificationSettingsFrame, RoomKind, RoomNotificationMode,
    RoomNotificationSetting, RoomNotificationState,
};
use matrix_sdk::notification_settings::{
    IsEncrypted, IsOneToOne, NotificationSettings, RoomNotificationMode as SdkMode,
};
use matrix_sdk::{Client, NotificationSettingsError, Room, RoomState};
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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

/// Which account default applies to `room`, classified as matrix-sdk's
/// `Room::notification_mode` does: one-to-one means exactly two active
/// members. An encryption state not yet known is asked of the homeserver.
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
        one_to_one: room.active_members_count() == 2,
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
async fn room_setting(settings: &NotificationSettings, room: &Room) -> RoomNotificationSetting {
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
    write_until_landed(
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
    .await?;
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
async fn account(settings: &NotificationSettings) -> AccountNotificationSettings {
    let mut defaults = NotificationDefaults::uniform(DefaultNotificationMode::AllMessages);
    for kind in RoomKind::ALL {
        defaults.set(kind, default_for(settings, kind).await);
    }
    AccountNotificationSettings { defaults }
}

/// Apply `change` to the account defaults and return the settings after the
/// write. Only the kinds whose mode differs are written. Each kind is its
/// own write, so an error part-way leaves the kinds before it written and
/// returns `Err` with no read-back; the route tells the client to read again.
/// The same holds for [`GatewayError::PushRulesChanged`]: each attempt
/// writes every kind the view does not show, so earlier kinds may stand.
pub(crate) async fn set_account(
    shared: &SharedNotificationSettings,
    client: &Client,
    change: AccountNotificationSettingsChange,
) -> Result<AccountNotificationSettings, GatewayError> {
    let settings = shared.get(client).await;
    let _writes = shared.0.writes.lock().await;
    write_until_landed(
        "account notification defaults",
        || {
            let settings = settings.clone();
            async move { write_defaults(&settings, change).await }
        },
        || {
            let settings = settings.clone();
            async move { defaults_show(&account(&settings).await.defaults, change) }
        },
    )
    .await?;
    Ok(account(&settings).await)
}

/// Whether `defaults` holds every mode `change` names.
fn defaults_show(
    defaults: &NotificationDefaults,
    change: AccountNotificationSettingsChange,
) -> bool {
    RoomKind::ALL.into_iter().all(|kind| {
        change
            .defaults
            .get(kind)
            .is_none_or(|mode| defaults.get(kind) == mode)
    })
}

/// Write each default `change` names that the view does not already hold.
async fn write_defaults(
    settings: &NotificationSettings,
    change: AccountNotificationSettingsChange,
) -> Result<(), GatewayError> {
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

/// Fan out `notification_settings.changed` for each change to the account's
/// push rules until `cancel` fires. The SDK signals a change whenever sync
/// delivers `m.push_rules`, so a write from Element, or the echo of Axon's
/// own, reaches every open client. A burst of signals becomes one frame.
///
/// `changes` is subscribed by the caller before sync starts, so the first
/// response's rules are not missed.
pub(crate) async fn watch(
    mut changes: broadcast::Receiver<()>,
    account_id: Uuid,
    live_tx: broadcast::Sender<LiveFrame>,
    cancel: CancellationToken,
) {
    loop {
        let received = tokio::select! {
            () = cancel.cancelled() => return,
            received = changes.recv() => received,
        };
        match received {
            Ok(()) | Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return,
        }
        let started_at = Instant::now();
        let mut coalesced = 0_u32;
        loop {
            match changes.try_recv() {
                Ok(()) | Err(TryRecvError::Lagged(_)) => coalesced += 1,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => break,
            }
        }
        tracing::debug!(
            target: "axon_sync::notification_settings",
            account_id = %account_id,
            coalesced,
            elapsed_us = started_at.elapsed().as_micros(),
            "push rules changed; fanning out notification_settings.changed"
        );
        let _ = live_tx.send(LiveFrame::NotificationSettingsChanged(
            NotificationSettingsFrame { account_id },
        ));
    }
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

    #[tokio::test]
    async fn a_burst_of_changes_is_one_frame() {
        let (changes_tx, changes_rx) = broadcast::channel(16);
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let account_id = Uuid::new_v4();
        for _ in 0..3 {
            changes_tx.send(()).unwrap();
        }
        let task = tokio::spawn(watch(changes_rx, account_id, live_tx, cancel.clone()));

        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), live_rx.recv())
            .await
            .expect("a frame")
            .expect("open bus");
        let LiveFrame::NotificationSettingsChanged(frame) = frame else {
            panic!("unexpected frame {frame:?}");
        };
        assert_eq!(frame.account_id, account_id);

        changes_tx.send(()).unwrap();
        let LiveFrame::NotificationSettingsChanged(_) =
            tokio::time::timeout(std::time::Duration::from_secs(5), live_rx.recv())
                .await
                .expect("a second frame for a later change")
                .expect("open bus")
        else {
            panic!("unexpected frame");
        };
        assert!(
            live_rx.try_recv().is_err(),
            "three queued signals and one later one make two frames"
        );

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_watcher_stops_when_the_sdk_drops_its_sender() {
        let (changes_tx, changes_rx) = broadcast::channel::<()>(16);
        let (live_tx, _live_rx) = broadcast::channel(16);
        let task = tokio::spawn(watch(
            changes_rx,
            Uuid::new_v4(),
            live_tx,
            CancellationToken::new(),
        ));
        drop(changes_tx);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the watcher returns")
            .unwrap();
    }
}
