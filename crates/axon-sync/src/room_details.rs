//! Coalesced `room_details.changed` frames (ADR 0126 decision 5).
//!
//! The primary sync dispatches a room's state one event at a time, with no
//! hook at the end of the room's batch, so producers mark each real change
//! here and one per-account flusher publishes a frame per room once the
//! account has been quiet for [`QUIET`]. Under continuous traffic it still
//! publishes [`MAX_DELAY`] after the first pending mark, so a busy account
//! cannot hold a frame back indefinitely. A room whose batch straddles a flush
//! gets a second frame; a frame is a signal to re-read, so that costs one
//! extra read and never loses a change. Producers can outlive the flusher
//! (SDK event handlers keep their context after the account run stops), so a
//! mark after it stops is published at once.
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_core::{LiveFrame, RoomDetailSource, RoomDetailsFrame};
use tokio::sync::{broadcast, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long the account must be quiet before pending frames go out.
const QUIET: Duration = Duration::from_millis(100);
/// The longest a mark waits while other marks keep arriving.
const MAX_DELAY: Duration = Duration::from_secs(1);
/// Pending rooms are published at once when this many are waiting, so a
/// large initial sync cannot grow the map with the account's room count.
const MAX_PENDING_ROOMS: usize = 256;

type Rooms = HashMap<String, BTreeSet<RoomDetailSource>>;

/// One account's coalescer; clones share it.
#[derive(Clone)]
pub(crate) struct RoomDetailsChanges(Arc<Shared>);

struct Shared {
    account_id: Uuid,
    live_tx: broadcast::Sender<LiveFrame>,
    pending: Mutex<Pending>,
    wake: Notify,
}

#[derive(Default)]
struct Pending {
    rooms: Rooms,
    /// Every mark of an account-wide source invalidates the same reads.
    /// Retain the first affected room of each for its frame instead of
    /// publishing one per room.
    account_wide: BTreeMap<RoomDetailSource, String>,
    /// Counts marks, so the flusher can tell whether any arrived while it
    /// slept.
    marks: u64,
    /// The flusher has stopped; marks publish without coalescing.
    closed: bool,
}

impl Pending {
    fn is_full(&self) -> bool {
        let account_wide_only: BTreeSet<_> = self
            .account_wide
            .values()
            .filter(|room_id| !self.rooms.contains_key(*room_id))
            .collect();
        self.rooms.len() + account_wide_only.len() >= MAX_PENDING_ROOMS
    }

    fn take_rooms(&mut self) -> Rooms {
        for (source, room_id) in std::mem::take(&mut self.account_wide) {
            self.rooms.entry(room_id).or_default().insert(source);
        }
        std::mem::take(&mut self.rooms)
    }
}

impl std::fmt::Debug for RoomDetailsChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomDetailsChanges")
            .field("account_id", &self.0.account_id)
            .finish_non_exhaustive()
    }
}

impl RoomDetailsChanges {
    pub(crate) fn new(account_id: Uuid, live_tx: broadcast::Sender<LiveFrame>) -> Self {
        Self(Arc::new(Shared {
            account_id,
            live_tx,
            pending: Mutex::new(Pending::default()),
            wake: Notify::new(),
        }))
    }

    /// Record that `source` changed for `room_id`. Call only after a write
    /// reported a real change.
    pub(crate) fn mark(&self, room_id: &str, source: RoomDetailSource) {
        let (wake, publish) = {
            let mut pending = self.lock();
            pending.marks = pending.marks.wrapping_add(1);
            // The flusher waits for the first pending mark only; later ones
            // are seen through `marks`, so they need no wakeup of their own.
            let wake = pending.rooms.is_empty() && pending.account_wide.is_empty();
            if source.is_account_wide() {
                pending
                    .account_wide
                    .entry(source)
                    .or_insert_with(|| room_id.to_owned());
            } else {
                pending
                    .rooms
                    .entry(room_id.to_owned())
                    .or_default()
                    .insert(source);
            }
            let publish = pending.closed || pending.is_full();
            (wake, publish.then(|| pending.take_rooms()))
        };
        match publish {
            Some(rooms) => self.publish(rooms),
            None if wake => self.0.wake.notify_one(),
            None => {}
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        // The lock guards plain data and is never held across an await or a
        // panic-prone call, so a poisoned guard still holds consistent data.
        self.0
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn marks(&self) -> u64 {
        self.lock().marks
    }

    fn flush(&self) {
        let rooms = self.lock().take_rooms();
        self.publish(rooms);
    }

    /// Publish what is pending and stop coalescing.
    fn close(&self) {
        let rooms = {
            let mut pending = self.lock();
            pending.closed = true;
            pending.take_rooms()
        };
        self.publish(rooms);
    }

    /// Take the pending marks without publishing them, for tests that drive
    /// a producer without the flusher.
    #[cfg(test)]
    pub(crate) fn take_pending(&self) -> Rooms {
        self.lock().take_rooms()
    }

    fn publish(&self, rooms: Rooms) {
        let account_id = self.0.account_id;
        for (room_id, sources) in rooms {
            tracing::trace!(%account_id, %room_id, ?sources, "room details changed");
            // No subscriber is not an error; clients re-read on reconnect.
            let _ = self
                .0
                .live_tx
                .send(LiveFrame::RoomDetailsChanged(RoomDetailsFrame {
                    account_id,
                    room_id,
                    sources,
                }));
        }
    }
}

/// The account run's flusher, canceled and joined with the run. Pending
/// frames are published on cancellation rather than dropped, and later marks
/// are published as they arrive.
pub(crate) async fn run(changes: RoomDetailsChanges, cancel: CancellationToken) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = changes.0.wake.notified() => {},
        }
        let first = Instant::now();
        let mut seen = changes.marks();
        loop {
            let wait = QUIET.min(MAX_DELAY.saturating_sub(first.elapsed()));
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    changes.close();
                    return;
                }
                _ = tokio::time::sleep(wait) => {},
            }
            let marks = changes.marks();
            if marks == seen || first.elapsed() >= MAX_DELAY {
                break;
            }
            seen = marks;
        }
        changes.flush();
    }
    changes.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axon_core::RoomDetailSource::{ImagePacks, MemberCounts, Metadata, SpaceGraph};

    fn received(rx: &mut broadcast::Receiver<LiveFrame>) -> Vec<(String, Vec<RoomDetailSource>)> {
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let LiveFrame::RoomDetailsChanged(frame) = frame else {
                panic!("unexpected frame {frame:?}");
            };
            frames.push((frame.room_id, frame.sources.into_iter().collect()));
        }
        frames.sort();
        frames
    }

    fn start() -> (
        RoomDetailsChanges,
        broadcast::Receiver<LiveFrame>,
        CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        let (live_tx, rx) = broadcast::channel(1024);
        let changes = RoomDetailsChanges::new(Uuid::new_v4(), live_tx);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run(changes.clone(), cancel.clone()));
        (changes, rx, cancel, task)
    }

    #[tokio::test(start_paused = true)]
    async fn one_room_batch_publishes_one_frame_with_the_union_of_sources() {
        let (changes, mut rx, cancel, task) = start();
        changes.mark("!a:x", Metadata);
        tokio::time::sleep(Duration::from_millis(20)).await;
        changes.mark("!a:x", Metadata);
        changes.mark("!a:x", MemberCounts);
        changes.mark("!b:x", Metadata);
        tokio::time::sleep(QUIET / 2).await;
        assert!(received(&mut rx).is_empty(), "published before quiet");
        tokio::time::sleep(QUIET * 2).await;
        assert_eq!(
            received(&mut rx),
            vec![
                ("!a:x".to_owned(), vec![Metadata, MemberCounts]),
                ("!b:x".to_owned(), vec![Metadata]),
            ]
        );
        tokio::time::sleep(MAX_DELAY * 2).await;
        assert!(received(&mut rx).is_empty(), "a room is published once");
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn account_wide_marks_coalesce_across_rooms() {
        let (changes, mut rx, cancel, task) = start();
        changes.mark("!first:x", SpaceGraph);
        changes.mark("!first:x", Metadata);
        changes.mark("!packs:x", ImagePacks);
        for room in 0..MAX_PENDING_ROOMS {
            changes.mark(&format!("!{room}:x"), SpaceGraph);
            changes.mark(&format!("!{room}:x"), ImagePacks);
        }
        assert!(received(&mut rx).is_empty());
        tokio::time::sleep(QUIET * 2).await;
        let mut frames = received(&mut rx);
        frames.sort();
        assert_eq!(
            frames,
            vec![
                ("!first:x".to_owned(), vec![Metadata, SpaceGraph]),
                ("!packs:x".to_owned(), vec![ImagePacks]),
            ]
        );
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_marks_still_publish_within_the_maximum_delay() {
        let (changes, mut rx, cancel, task) = start();
        let started = Instant::now();
        let mut first_seen = None;
        while started.elapsed() < MAX_DELAY * 3 {
            changes.mark("!busy:x", Metadata);
            tokio::time::sleep(QUIET / 4).await;
            if first_seen.is_none() && !received(&mut rx).is_empty() {
                first_seen = Some(started.elapsed());
            }
        }
        let first_seen = first_seen.expect("continuous traffic starved the frame");
        assert!(first_seen <= MAX_DELAY + QUIET, "{first_seen:?}");
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_map_publishes_at_once() {
        let (changes, mut rx, cancel, task) = start();
        for room in 0..MAX_PENDING_ROOMS {
            changes.mark(&format!("!{room}:x"), Metadata);
        }
        assert_eq!(received(&mut rx).len(), MAX_PENDING_ROOMS);
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn an_account_wide_room_counts_toward_the_flush_limit_once() {
        let (changes, mut rx, cancel, task) = start();
        for room in 0..MAX_PENDING_ROOMS - 1 {
            changes.mark(&format!("!{room}:x"), Metadata);
        }
        changes.mark("!0:x", SpaceGraph);
        assert!(received(&mut rx).is_empty(), "an existing room counts once");
        changes.mark("!extra:x", Metadata);
        let frames = received(&mut rx);
        assert_eq!(frames.len(), MAX_PENDING_ROOMS);
        assert!(frames.contains(&("!0:x".to_owned(), vec![Metadata, SpaceGraph])));

        for room in 0..MAX_PENDING_ROOMS - 1 {
            changes.mark(&format!("!{room}:x"), Metadata);
        }
        assert!(received(&mut rx).is_empty());
        changes.mark("!graph:x", SpaceGraph);
        let frames = received(&mut rx);
        assert_eq!(frames.len(), MAX_PENDING_ROOMS);
        assert!(frames.contains(&("!graph:x".to_owned(), vec![SpaceGraph])));

        // Two account-wide sources waiting on one room are one frame.
        for room in 0..MAX_PENDING_ROOMS - 2 {
            changes.mark(&format!("!{room}:x"), Metadata);
        }
        changes.mark("!both:x", SpaceGraph);
        changes.mark("!both:x", ImagePacks);
        assert!(received(&mut rx).is_empty());
        changes.mark("!extra:x", Metadata);
        let frames = received(&mut rx);
        assert_eq!(frames.len(), MAX_PENDING_ROOMS);
        assert!(frames.contains(&("!both:x".to_owned(), vec![SpaceGraph, ImagePacks])));
        cancel.cancel();
        task.await.unwrap();
    }

    /// SDK handlers keep their context after the run stops; their marks
    /// must still reach clients connected across an account restart.
    #[tokio::test(start_paused = true)]
    async fn marks_after_the_flusher_stops_publish_at_once() {
        let (changes, mut rx, cancel, task) = start();
        cancel.cancel();
        task.await.unwrap();
        changes.mark("!late:x", Metadata);
        assert_eq!(
            received(&mut rx),
            vec![("!late:x".to_owned(), vec![Metadata])]
        );
    }

    /// Only the first pending mark wakes the flusher. Marks that arrive while
    /// it waits out the quiet period are seen through the mark count, so they
    /// leave no permit behind to run an empty extra cycle.
    #[tokio::test(start_paused = true)]
    async fn later_marks_do_not_leave_a_wakeup_behind() {
        let (live_tx, _rx) = broadcast::channel(8);
        let changes = RoomDetailsChanges::new(Uuid::new_v4(), live_tx);
        let wakeup = |changes: &RoomDetailsChanges| {
            let changes = changes.clone();
            async move {
                tokio::time::timeout(Duration::from_millis(1), changes.0.wake.notified())
                    .await
                    .is_ok()
            }
        };
        changes.mark("!a:x", Metadata);
        assert!(wakeup(&changes).await, "the first mark wakes the flusher");
        changes.mark("!a:x", MemberCounts);
        changes.mark("!b:x", Metadata);
        assert!(!wakeup(&changes).await, "a stale permit was left behind");
        changes.flush();
        changes.mark("!c:x", Metadata);
        assert!(
            wakeup(&changes).await,
            "the first mark after a flush wakes it again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_publishes_pending_frames() {
        let (changes, mut rx, cancel, task) = start();
        changes.mark("!a:x", MemberCounts);
        tokio::task::yield_now().await;
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(
            received(&mut rx),
            vec![("!a:x".to_owned(), vec![MemberCounts])]
        );
    }
}
