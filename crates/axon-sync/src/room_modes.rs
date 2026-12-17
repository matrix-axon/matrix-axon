//! Keep each joined room's notification mode in `room_notification_modes`
//! for the room list, and announce changes (ADR 0145 § 1).
//!
//! matrix-sdk evaluates the account's push rules; this module copies the
//! answer. One task per sync run, [`watch`], is the only writer. It captures
//! every joined room when the run starts, and again when:
//!
//! - sync delivers `m.push_rules`, so a change made in Element reaches the list;
//! - one of Axon's own writes ends. matrix-sdk does not signal a change to
//!   its rules made locally, so the gateway signals it through
//!   [`SharedNotificationSettings::written`];
//! - [`RESWEEP`] has passed, which retries a failed write and recovers a lost
//!   signal.
//!
//! It also captures single rooms as the SDK reports updates to them. The mode
//! in force on a room on the account default depends on its member count and
//! encryption, and those change without any push rule changing.
//!
//! `notification_settings.changed` goes out after the rows are stored, so a
//! client that answers it with a room-list delta (ADR 0134) reads the new
//! modes.
//!
//! [`SharedNotificationSettings::written`]: crate::notification_settings::SharedNotificationSettings::written

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_core::{
    LiveFrame, NotificationDefaults, NotificationSettingsFrame, RoomKind, RoomListNotification,
    RoomNotificationMode, RoomNotificationSetting,
};
use axon_store::Store;
use matrix_sdk::notification_settings::NotificationSettings;
use matrix_sdk::ruma::{OwnedRoomId, RoomId};
use matrix_sdk::{Client, Room, RoomState};
use matrix_sdk_base::RoomInfoNotableUpdate;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How often every joined room is captured again without a signal.
const RESWEEP: Duration = Duration::from_secs(300);

/// A full pass slower than this is logged at `info` even when it changed
/// nothing, so a large account's cost shows without debug logging.
const SLOW_PASS: Duration = Duration::from_secs(1);

/// Rooms written per statement, so an account-default change on an account
/// with thousands of rooms does not hold one long statement.
const WRITE_CHUNK: usize = 500;

/// Which rooms a capture covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Every joined room. `prune` also drops the rows of rooms the account
    /// is no longer in.
    All {
        prune: bool,
    },
    Rooms(HashSet<OwnedRoomId>),
}

/// Captures rooms' modes into the store. A trait so [`watch`]'s signal
/// handling is tested without a client or a database.
pub(crate) trait RoomModes: Send {
    /// Bring the stored modes of `scope` up to date and return how many rows
    /// changed. A failed write is logged and left for the next capture.
    fn capture(&mut self, scope: Scope) -> impl Future<Output = u64> + Send;
}

/// What wakes [`watch`]. Subscribed by the caller before sync starts, so the
/// first response is not missed.
pub(crate) struct Signals {
    /// Sync delivered `m.push_rules`.
    pub(crate) rules: broadcast::Receiver<()>,
    /// One of Axon's own push-rule writes ended.
    pub(crate) written: Arc<Notify>,
    /// A room's SDK info changed.
    pub(crate) rooms: broadcast::Receiver<RoomInfoNotableUpdate>,
}

struct Wake {
    scope: Scope,
    /// Send the frame even if no room's mode changed: the push rules did, and
    /// the account defaults are read from them too.
    announce: bool,
}

impl Signals {
    /// The next wake, with any queued signals of the same kind folded in.
    /// `None` when the SDK dropped a channel: its client is gone.
    async fn next(&mut self) -> Option<Wake> {
        tokio::select! {
            received = self.rules.recv() => {
                if matches!(received, Err(RecvError::Closed)) {
                    return None;
                }
                while !matches!(
                    self.rules.try_recv(),
                    Err(TryRecvError::Empty | TryRecvError::Closed)
                ) {}
                Some(Wake { scope: Scope::All { prune: false }, announce: true })
            }
            () = self.written.notified() => {
                Some(Wake { scope: Scope::All { prune: false }, announce: false })
            }
            received = self.rooms.recv() => {
                let mut rooms = HashSet::new();
                let mut lagged = false;
                match received {
                    Ok(update) => { rooms.insert(update.room_id); }
                    Err(RecvError::Lagged(_)) => lagged = true,
                    Err(RecvError::Closed) => return None,
                }
                // At most one channel's worth, so a steady stream of updates
                // cannot keep this from returning.
                for _ in 0..self.rooms.len() {
                    match self.rooms.try_recv() {
                        Ok(update) => { rooms.insert(update.room_id); }
                        Err(TryRecvError::Lagged(_)) => lagged = true,
                        Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                    }
                }
                // The missed updates name rooms nobody can list now.
                let scope = if lagged { Scope::All { prune: false } } else { Scope::Rooms(rooms) };
                Some(Wake { scope, announce: false })
            }
        }
    }
}

/// Capture modes and fan out `notification_settings.changed` until `cancel`
/// fires or the SDK's channels close. See the module docs.
pub(crate) async fn watch(
    mut signals: Signals,
    mut modes: impl RoomModes,
    account_id: Uuid,
    live_tx: broadcast::Sender<LiveFrame>,
    cancel: CancellationToken,
) {
    let mut resweep = tokio::time::interval_at(tokio::time::Instant::now() + RESWEEP, RESWEEP);
    resweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The startup capture never prunes: the SDK may still be loading the
    // account's rooms, and a missing room would lose its row (ADR 0070).
    let mut wake = Wake {
        scope: Scope::All { prune: false },
        announce: false,
    };
    loop {
        let started_at = Instant::now();
        let changed = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            changed = modes.capture(wake.scope) => changed,
        };
        if wake.announce || changed > 0 {
            tracing::debug!(
                target: "axon_sync::notification_settings",
                account_id = %account_id,
                push_rules = wake.announce,
                rooms_changed = changed,
                elapsed_us = started_at.elapsed().as_micros(),
                "notification modes captured; fanning out notification_settings.changed"
            );
            let _ = live_tx.send(LiveFrame::NotificationSettingsChanged(
                NotificationSettingsFrame { account_id },
            ));
        }
        wake = tokio::select! {
            () = cancel.cancelled() => return,
            next = signals.next() => match next {
                Some(wake) => wake,
                None => return,
            },
            _ = resweep.tick() => Wake {
                scope: Scope::All { prune: true },
                announce: false,
            },
        };
    }
}

/// [`RoomModes`] over a client's shared push-rule view.
pub(crate) struct SdkRoomModes {
    client: Client,
    settings: NotificationSettings,
    store: Store,
    account_id: Uuid,
    /// What the store holds, so an unchanged room costs no write. Updated
    /// only after a write succeeds.
    stored: HashMap<OwnedRoomId, RoomListNotification>,
    /// No full pass has run yet in this sync run.
    first_pass: bool,
    /// Rows written by room-update captures since the last full pass.
    changed_by_updates: u64,
}

impl SdkRoomModes {
    /// `settings` must be `client`'s shared view, the one the gateway writes
    /// through. The cache is seeded from the store, so a restart writes and
    /// announces only what changed while Axon was down.
    pub(crate) async fn new(
        client: Client,
        settings: NotificationSettings,
        store: Store,
        account_id: Uuid,
    ) -> Self {
        let stored = match store.room_notification_modes(account_id).await {
            Ok(rows) => rows
                .into_iter()
                .filter_map(|(room_id, modes)| Some((RoomId::parse(room_id).ok()?, modes)))
                .collect(),
            Err(err) => {
                // The upsert skips rows that already match, so this costs
                // reads, not a room-list delta of every room.
                tracing::warn!(%account_id, error = %err, "failed to read stored notification modes; starting that cache empty");
                HashMap::new()
            }
        };
        Self {
            client,
            settings,
            store,
            account_id,
            stored,
            first_pass: true,
            changed_by_updates: 0,
        }
    }

    async fn prune(&mut self, joined: &[Room]) {
        // An empty list may only mean the rooms have not loaded, and pruning
        // against it would delete every row.
        if joined.is_empty() {
            return;
        }
        let ids: HashSet<&RoomId> = joined.iter().map(|room| room.room_id()).collect();
        if self.stored.keys().all(|id| ids.contains(&**id)) {
            return;
        }
        let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
        match self
            .store
            .delete_stale_room_notification_modes(self.account_id, &names)
            .await
        {
            Ok(()) => self.stored.retain(|id, _| ids.contains(&**id)),
            Err(err) => {
                tracing::warn!(account_id = %self.account_id, error = %err, "failed to prune stale notification modes");
            }
        }
    }
}

impl RoomModes for SdkRoomModes {
    async fn capture(&mut self, scope: Scope) -> u64 {
        let started_at = Instant::now();
        let full = matches!(scope, Scope::All { .. });
        let rooms: Vec<Room> = match scope {
            Scope::All { prune } => {
                let joined = self.client.joined_rooms();
                if prune {
                    self.prune(&joined).await;
                }
                joined
            }
            Scope::Rooms(ids) => ids
                .iter()
                .filter_map(|id| self.client.get_room(id))
                .filter(|room| room.state() == RoomState::Joined)
                .collect(),
        };
        if rooms.is_empty() {
            return 0;
        }
        let rooms_seen = rooms.len();
        let defaults = crate::notification_settings::account(&self.settings)
            .await
            .defaults;
        let mut moved = Vec::new();
        for room in rooms {
            let setting = crate::notification_settings::room_setting(&self.settings, &room).await;
            let modes = RoomListNotification {
                setting,
                effective: match setting {
                    RoomNotificationSetting::Mode(mode) => Some(mode),
                    RoomNotificationSetting::Default => {
                        let encryption = room.encryption_state();
                        local_default(
                            &defaults,
                            crate::notification_settings::is_one_to_one(&room),
                            (!encryption.is_unknown()).then(|| encryption.is_encrypted()),
                        )
                    }
                },
            };
            if self.stored.get(room.room_id()) != Some(&modes) {
                moved.push((room.room_id().to_string(), modes));
            }
        }
        let evaluated = started_at.elapsed();
        let room_count = rooms_seen;
        let mut changed = 0;
        let mut failed = 0;
        for chunk in moved.chunks(WRITE_CHUNK) {
            match self
                .store
                .upsert_room_notification_modes(self.account_id, chunk)
                .await
            {
                Ok(rows) => {
                    changed += rows;
                    self.stored.extend(
                        chunk
                            .iter()
                            .filter_map(|(id, modes)| Some((RoomId::parse(id).ok()?, *modes))),
                    );
                }
                Err(err) => {
                    failed += chunk.len();
                    tracing::warn!(account_id = %self.account_id, rooms = chunk.len(), error = %err, "failed to store notification modes; the next sweep retries");
                }
            }
        }
        // A pass over every room is the cost that grows with the account, so
        // it is logged where an operator sees it: the run's first pass, any
        // pass that wrote, and any slow one. The rest are debug, so a quiet
        // account does not log every resweep. Room updates write at debug, so
        // the full pass also reports what they wrote since the last one: on a
        // fresh sign-in the rooms arrive, and are written, before the first
        // full pass that finds any.
        let elapsed = started_at.elapsed();
        let by_updates = if full {
            std::mem::take(&mut self.changed_by_updates)
        } else {
            self.changed_by_updates += changed;
            0
        };
        if full
            && (self.first_pass
                || changed > 0
                || by_updates > 0
                || failed > 0
                || elapsed >= SLOW_PASS)
        {
            tracing::info!(
                target: "axon_sync::notification_settings",
                account_id = %self.account_id,
                rooms = room_count,
                rooms_changed = changed,
                rooms_changed_by_room_updates = by_updates,
                rooms_failed = failed,
                evaluate_ms = evaluated.as_millis(),
                write_ms = (elapsed - evaluated).as_millis(),
                "captured every joined room's notification mode"
            );
        } else {
            tracing::debug!(
                target: "axon_sync::notification_settings",
                account_id = %self.account_id,
                full,
                rooms = room_count,
                rooms_changed = changed,
                elapsed_us = elapsed.as_micros(),
                "captured notification modes"
            );
        }
        if full {
            self.first_pass = false;
        }
        changed
    }
}

/// The account default for a room of this kind, from local state alone.
/// `encrypted` is `None` while the SDK does not know, and then the answer is
/// known only if both defaults agree. Asking the homeserver, as a single
/// room's read does, could cost one request per room here.
fn local_default(
    defaults: &NotificationDefaults,
    one_to_one: bool,
    encrypted: Option<bool>,
) -> Option<RoomNotificationMode> {
    let default = |encrypted| {
        defaults.get(RoomKind {
            one_to_one,
            encrypted,
        })
    };
    match encrypted {
        Some(encrypted) => Some(default(encrypted).into()),
        None if default(true) == default(false) => Some(default(true).into()),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use axon_core::DefaultNotificationMode;
    use matrix_sdk::ruma::room_id;
    use matrix_sdk_base::RoomInfoNotableUpdateReasons;
    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn an_unknown_encryption_state_is_settled_only_by_agreeing_defaults() {
        use DefaultNotificationMode::{AllMessages, MentionsAndKeywordsOnly};
        let mut defaults = NotificationDefaults::uniform(AllMessages);
        assert_eq!(
            local_default(&defaults, false, None),
            Some(RoomNotificationMode::AllMessages)
        );

        defaults.group_encrypted = MentionsAndKeywordsOnly;
        assert_eq!(local_default(&defaults, false, None), None);
        assert_eq!(
            local_default(&defaults, false, Some(true)),
            Some(RoomNotificationMode::MentionsAndKeywordsOnly)
        );
        assert_eq!(
            local_default(&defaults, false, Some(false)),
            Some(RoomNotificationMode::AllMessages)
        );
        assert_eq!(
            local_default(&defaults, true, None),
            Some(RoomNotificationMode::AllMessages),
            "the one-to-one defaults still agree"
        );
    }

    /// Reports each capture's scope and answers with the next scripted count,
    /// so a test steps the watcher one capture at a time.
    struct Scripted {
        scopes: mpsc::UnboundedSender<Scope>,
        changed: mpsc::UnboundedReceiver<u64>,
    }

    impl RoomModes for Scripted {
        async fn capture(&mut self, scope: Scope) -> u64 {
            self.scopes.send(scope).unwrap();
            self.changed.recv().await.unwrap()
        }
    }

    struct Harness {
        rules: broadcast::Sender<()>,
        written: Arc<Notify>,
        rooms: broadcast::Sender<RoomInfoNotableUpdate>,
        scopes: mpsc::UnboundedReceiver<Scope>,
        changed: mpsc::UnboundedSender<u64>,
        live: broadcast::Receiver<LiveFrame>,
        account_id: Uuid,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    const ALL: Scope = Scope::All { prune: false };

    impl Harness {
        fn start() -> Self {
            let (rules, rules_rx) = broadcast::channel(4);
            let (rooms, rooms_rx) = broadcast::channel(4);
            let (scopes_tx, scopes) = mpsc::unbounded_channel();
            let (changed, changed_rx) = mpsc::unbounded_channel();
            let (live_tx, live) = broadcast::channel(16);
            let written = Arc::new(Notify::new());
            let cancel = CancellationToken::new();
            let account_id = Uuid::new_v4();
            let task = tokio::spawn(watch(
                Signals {
                    rules: rules_rx,
                    written: written.clone(),
                    rooms: rooms_rx,
                },
                Scripted {
                    scopes: scopes_tx,
                    changed: changed_rx,
                },
                account_id,
                live_tx,
                cancel.clone(),
            ));
            Self {
                rules,
                written,
                rooms,
                scopes,
                changed,
                live,
                account_id,
                cancel,
                task,
            }
        }

        fn room_update(&self, room_id: &RoomId) {
            self.rooms
                .send(RoomInfoNotableUpdate {
                    room_id: room_id.to_owned(),
                    reasons: RoomInfoNotableUpdateReasons::empty(),
                })
                .unwrap();
        }

        async fn scope(&mut self) -> Scope {
            self.scopes.recv().await.expect("a capture")
        }

        /// Finish the capture in progress with `changed` rows, and wait until
        /// the watcher is idle again.
        async fn finish(&self, changed: u64) {
            self.changed.send(changed).unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        fn frames(&mut self) -> usize {
            let mut frames = 0;
            while let Ok(frame) = self.live.try_recv() {
                let LiveFrame::NotificationSettingsChanged(frame) = frame else {
                    panic!("unexpected frame {frame:?}");
                };
                assert_eq!(frame.account_id, self.account_id);
                frames += 1;
            }
            frames
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_frame_follows_the_stored_rows() {
        let mut h = Harness::start();
        assert_eq!(h.scope().await, ALL, "a run starts with every room");
        h.finish(0).await;
        assert_eq!(h.frames(), 0, "nothing changed while Axon was down");

        for _ in 0..3 {
            h.rules.send(()).unwrap();
        }
        assert_eq!(h.scope().await, ALL);
        assert_eq!(h.frames(), 0, "no frame while the rows are being written");
        h.finish(0).await;
        assert_eq!(
            h.frames(),
            1,
            "a burst of rule changes is one frame, sent even when no room moved"
        );
        assert!(h.scopes.try_recv().is_err(), "and one capture");
    }

    #[tokio::test(start_paused = true)]
    async fn axons_own_write_and_the_resweep_announce_only_changes() {
        let mut h = Harness::start();
        h.scope().await;
        h.finish(0).await;

        h.written.notify_one();
        assert_eq!(h.scope().await, ALL);
        h.finish(1).await;
        assert_eq!(h.frames(), 1);

        assert_eq!(
            h.scope().await,
            Scope::All { prune: true },
            "only the resweep prunes"
        );
        h.finish(0).await;
        assert_eq!(h.frames(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn room_updates_are_captured_together_and_a_gap_captures_every_room() {
        let mut h = Harness::start();
        h.scope().await;
        let (a, b) = (room_id!("!a:localhost"), room_id!("!b:localhost"));
        h.room_update(a);
        h.room_update(b);
        h.room_update(a);
        h.finish(0).await;
        assert_eq!(
            h.scope().await,
            Scope::Rooms(HashSet::from([a.to_owned(), b.to_owned()]))
        );
        // One more than the channel holds, while the capture is in progress.
        for _ in 0..5 {
            h.room_update(a);
        }
        h.finish(0).await;
        assert_eq!(h.frames(), 0, "an ordinary room update changes no mode");
        assert_eq!(h.scope().await, ALL, "a lost update could name any room");
        h.finish(2).await;
        assert_eq!(h.frames(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_ends_a_capture_in_progress() {
        let mut h = Harness::start();
        h.scope().await;
        h.cancel.cancel();
        h.task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_watcher_stops_when_the_sdk_drops_its_sender() {
        let mut h = Harness::start();
        h.scope().await;
        h.finish(0).await;
        drop(h.rules);
        tokio::time::timeout(Duration::from_secs(5), h.task)
            .await
            .expect("the watcher returns")
            .unwrap();
    }
}
