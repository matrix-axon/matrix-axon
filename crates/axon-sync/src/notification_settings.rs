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
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error::GatewayError;

/// One installed client's push-rule view, built on first use. Clones share
/// it.
#[derive(Clone, Default)]
pub(crate) struct SharedNotificationSettings(Arc<OnceCell<NotificationSettings>>);

impl SharedNotificationSettings {
    /// The view, built from `client` the first time. `client` must be the
    /// client this cell was installed beside.
    pub(crate) async fn get(&self, client: &Client) -> NotificationSettings {
        self.0
            .get_or_init(|| client.notification_settings())
            .await
            .clone()
    }
}

impl std::fmt::Debug for SharedNotificationSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedNotificationSettings")
            .field("built", &self.0.initialized())
            .finish()
    }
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

/// `room`'s setting and the mode it produces.
pub(crate) async fn room_state(
    settings: &NotificationSettings,
    room: &Room,
) -> Result<RoomNotificationState, GatewayError> {
    let setting = match settings
        .get_user_defined_room_notification_mode(room.room_id())
        .await
    {
        Some(mode) => RoomNotificationSetting::Mode(from_sdk(mode)),
        None => RoomNotificationSetting::Default,
    };
    let default = default_for(settings, room_kind(room).await?).await;
    Ok(RoomNotificationState {
        setting,
        effective: effective(setting, default),
    })
}

/// Give `room` `setting`. [`Default`](RoomNotificationSetting::Default)
/// deletes the room's user-defined rules; a mode replaces them with the one
/// rule the SDK writes for it. Both are no-ops when nothing would change.
pub(crate) async fn set_room(
    settings: &NotificationSettings,
    room: &Room,
    setting: RoomNotificationSetting,
) -> Result<(), GatewayError> {
    let room_id = room.room_id();
    match setting {
        RoomNotificationSetting::Default => settings.delete_user_defined_room_rules(room_id).await,
        RoomNotificationSetting::Mode(mode) => {
            settings
                .set_room_notification_mode(room_id, to_sdk(mode))
                .await
        }
    }
    .map_err(map_settings_err)
}

/// The account's notification settings.
pub(crate) async fn account(settings: &NotificationSettings) -> AccountNotificationSettings {
    let mut defaults = NotificationDefaults::uniform(DefaultNotificationMode::AllMessages);
    for kind in RoomKind::ALL {
        defaults.set(kind, default_for(settings, kind).await);
    }
    AccountNotificationSettings { defaults }
}

/// Apply `change` to the account defaults, writing only the kinds whose mode
/// changes. Each kind is its own write, so a failure part-way leaves the
/// kinds before it written; the caller reads the settings back either way.
pub(crate) async fn set_account(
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
