//! Load the events that a held room's read receipts name (issues #1313 and
//! #1725, ADR 0070).
//!
//! matrix-sdk can match a read receipt only to an event in the room's event
//! cache. One it cannot match stays in `ReadReceipts::pending`, and while it is
//! there Axon holds every rise in the room's unread counts unless it can prove
//! the receipt stale (`engine::pending_receipts_stale`). Nothing else loads the
//! missing event: Axon's history backfill bypasses the event cache. So a room
//! whose receipt cannot be proved stale would show 0 unread for good.
//!
//! matrix-sdk also counts only the events in memory, and a restart or a limited
//! sync leaves only the newest chunk there. If the room's read position is in an
//! older one, the counts fall although nothing was read, so Axon holds the fall.
//! Loading the older chunks again ends that hold too.
//!
//! This worker pages such a room back until its receipts no longer hold the
//! counts. matrix-sdk recounts after every page, in the homeserver's order, and
//! the unread watcher then writes the counts, on the room update that follows or
//! in its next re-sweep. The worker itself writes nothing but the event cache.
//!
//! Its requests go through the homeserver load gate (ADR 0122), and a room whose
//! page fails waits as long as history backfill would make it (ADR 0121). Pages
//! the event cache has on disk send no request.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_store::Store;
use matrix_sdk::event_cache::{EventCacheError, RoomEventCache};
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, RoomId};
use matrix_sdk::{Client, Room};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::backfill::{failure_record, send_page, PageFailure};
use crate::engine::HeldFall;
use crate::homeserver_gate::HomeserverGate;

/// Events per page.
const PAGE_SIZE: u16 = 50;

/// Pages requested per attempt. The events wanted are normally just behind the
/// first sync window, and each page loaded here stays in the event cache.
const MAX_PAGES: usize = 10;

/// Chunks loaded from the event cache's disk per attempt. They have a bound of
/// their own because they send no request and can hold a single event each: were
/// they counted as pages, a room with many small ones would never be paged
/// further back, since a restart leaves only the newest in memory.
const MAX_STORED_CHUNKS: usize = 100;

/// Bound on one `/messages` request, which is sent once.
const PAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a held room waits before it is paged. A receipt can reach Axon just
/// before the event it names, and then the hold ends without any paging, which
/// could not find that event anyway.
const GRACE: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(10)
};

/// Rooms whose unread counts are held, waiting for this worker.
#[derive(Default)]
pub(crate) struct HeldRooms {
    state: Mutex<State>,
    wake: Notify,
}

#[derive(Default)]
struct State {
    /// With the time each room was queued.
    waiting: HashMap<OwnedRoomId, Instant>,
    /// Events an attempt could not load. Trying them again would load the same
    /// history.
    unmatched: HashMap<OwnedRoomId, HashSet<OwnedEventId>>,
    failed: HashMap<OwnedRoomId, FailedRoom>,
    /// Rooms where it is a fall that is held.
    falls: HashMap<OwnedRoomId, HeldFall>,
}

/// A room whose last attempts all failed.
#[derive(Clone, Copy)]
struct FailedRoom {
    failures: i32,
    timeouts: i32,
    retry_at: Instant,
}

impl HeldRooms {
    /// Queue `room_id` to have the events `wanted` loaded, unless its last
    /// attempt failed too recently, or attempts have already ended without
    /// reaching any of them.
    pub(crate) fn hold(&self, room_id: &RoomId, wanted: &[String]) {
        let now = Instant::now();
        let mut state = self.lock();
        let tried = state.unmatched.get(room_id);
        let hopeless = wanted
            .iter()
            .all(|id| tried.is_some_and(|tried| tried.iter().any(|tried| tried.as_str() == id)));
        let too_soon = state
            .failed
            .get(room_id)
            .is_some_and(|failed| now < failed.retry_at);
        if hopeless || too_soon {
            return;
        }
        // A room that is already waiting keeps its place.
        if let Entry::Vacant(place) = state.waiting.entry(room_id.to_owned()) {
            place.insert(now);
            drop(state);
            self.wake.notify_one();
        }
    }

    /// Replace the fall held in `room_id` by what `next` makes of it.
    pub(crate) fn keep(
        &self,
        room_id: &RoomId,
        next: impl FnOnce(Option<HeldFall>) -> HeldFall,
    ) -> HeldFall {
        let mut state = self.lock();
        let fall = next(state.falls.remove(room_id));
        state.falls.insert(room_id.to_owned(), fall.clone());
        fall
    }

    /// No fall is held in `room_id` any more.
    pub(crate) fn fall_ended(&self, room_id: &RoomId) {
        self.lock().falls.remove(room_id);
    }

    /// The events that attempts on `room_id` ended without reaching.
    fn tried(&self, room_id: &RoomId) -> HashSet<OwnedEventId> {
        let state = self.lock();
        state.unmatched.get(room_id).cloned().unwrap_or_default()
    }

    /// The room that has waited longest, and since when.
    fn take(&self) -> Option<(OwnedRoomId, Instant)> {
        let mut state = self.lock();
        let (room_id, _) = state
            .waiting
            .iter()
            .min_by_key(|(_, queued_at)| **queued_at)?;
        let room_id = room_id.clone();
        state.waiting.remove_entry(&room_id)
    }

    /// The room that has waited longest, once it has waited for [`GRACE`].
    async fn next(&self) -> OwnedRoomId {
        loop {
            // `notify_one` keeps a wake that arrives between these two lines.
            if let Some((room_id, queued_at)) = self.take() {
                tokio::time::sleep_until(queued_at + GRACE).await;
                return room_id;
            }
            self.wake.notified().await;
        }
    }

    /// Remember how `room_id`'s attempt ended. Returns how long the room now
    /// waits, if the attempt failed.
    fn record(&self, room_id: OwnedRoomId, attempt: &Attempt) -> Option<Duration> {
        let mut state = self.lock();
        // Queued again while it was being paged: this attempt answers that too.
        // A newer receipt is queued by the next capture or re-sweep.
        state.waiting.remove(&room_id);
        let before = state.failed.remove(&room_id);
        match attempt {
            Attempt::Released => {
                state.unmatched.remove(&room_id);
                None
            }
            Attempt::NotInHistory(missing) | Attempt::BudgetSpent(missing) => {
                state
                    .unmatched
                    .insert(room_id, missing.iter().cloned().collect());
                None
            }
            // What is still missing stays marked as tried.
            Attempt::RestTried => None,
            Attempt::Failed(failure, _) => {
                let (failures, timeouts) =
                    before.map_or((0, 0), |room| (room.failures, room.timeouts));
                let record = failure_record(*failure, failures, 0, timeouts);
                state.failed.insert(
                    room_id,
                    FailedRoom {
                        failures: failures.saturating_add(1),
                        timeouts: timeouts.saturating_add(i32::from(record.timed_out)),
                        retry_at: Instant::now() + record.retry_after,
                    },
                );
                Some(record.retry_after)
            }
            Attempt::Cancelled => None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("held-rooms lock")
    }
}

/// How one room's attempt ended.
#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    /// The receipts no longer hold the room's counts.
    Released,
    /// The only events still missing are ones that an earlier attempt already
    /// ended without reaching.
    RestTried,
    /// The whole history is loaded, and these receipts name none of it.
    NotInHistory(Vec<OwnedEventId>),
    /// [`MAX_PAGES`] or [`MAX_STORED_CHUNKS`] was not enough to reach the events
    /// of these receipts.
    BudgetSpent(Vec<OwnedEventId>),
    /// A page failed.
    Failed(PageFailure, String),
    /// The worker was told to stop.
    Cancelled,
}

/// What an attempt has loaded so far.
#[derive(Debug, Default, PartialEq, Eq)]
struct Loaded {
    /// Pages requested from the homeserver.
    pages: usize,
    /// Chunks read from the event cache's disk.
    stored_chunks: usize,
}

/// Why a page was not loaded.
enum PageError {
    Cache(EventCacheError),
    Homeserver(matrix_sdk::Error),
    TimedOut,
    Cancelled,
}

impl From<EventCacheError> for PageError {
    fn from(err: EventCacheError) -> Self {
        Self::Cache(err)
    }
}

impl From<PageError> for Attempt {
    fn from(err: PageError) -> Self {
        match err {
            PageError::Cache(err) => Self::Failed(PageFailure::StoreWrite, err.to_string()),
            // The worker cannot drop the event cache's token as backfill drops
            // its own, so a rejected one is an ordinary failure.
            PageError::Homeserver(err) => {
                Self::Failed(PageFailure::of(&err, false), err.to_string())
            }
            PageError::TimedOut => Self::Failed(PageFailure::TimedOut, "timed out".to_owned()),
            PageError::Cancelled => Self::Cancelled,
        }
    }
}

/// Whether nothing holds a room's counts any more. Behind a seam so the worker
/// is testable without Postgres; [`ReceiptHolds`] is the production
/// implementation.
pub(crate) trait Holds {
    async fn released(&self, room: &Room) -> bool;
}

/// [`Holds`] by the unread watcher's own rule.
pub(crate) struct ReceiptHolds<'a> {
    pub(crate) store: &'a Store,
    pub(crate) account_id: Uuid,
}

impl Holds for ReceiptHolds<'_> {
    async fn released(&self, room: &Room) -> bool {
        crate::engine::receipts_release(room, self.store, self.account_id).await
    }
}

/// Settle held rooms one at a time until `cancel` fires. Wait for this to return
/// rather than dropping it: see [`settle`].
pub(crate) async fn run(
    client: &Client,
    gate: &Arc<HomeserverGate>,
    account_id: Uuid,
    held: &HeldRooms,
    holds: &impl Holds,
    cancel: &CancellationToken,
) {
    loop {
        let room_id = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            room_id = held.next() => room_id,
        };
        let Some(room) = client.get_room(&room_id) else {
            continue;
        };
        let mut loaded = Loaded::default();
        let tried = held.tried(&room_id);
        let attempt = settle(&room, gate, holds, &tried, cancel, &mut loaded).await;
        let retry_in = held.record(room_id.clone(), &attempt);
        let Loaded {
            pages,
            stored_chunks,
        } = loaded;
        match &attempt {
            Attempt::Released | Attempt::RestTried if pages + stored_chunks == 0 => {}
            Attempt::Released => tracing::info!(
                %account_id, %room_id, pages, stored_chunks,
                "loaded the events that the read receipts holding this room's unread counts name"
            ),
            Attempt::RestTried => tracing::info!(
                %account_id, %room_id, pages, stored_chunks,
                "loaded a room's read position again; it still has read receipts whose events were not found"
            ),
            Attempt::NotInHistory(missing) => tracing::info!(
                %account_id, %room_id, pages, stored_chunks, ?missing,
                "read receipts name events that are not in the room's history; its unread counts stay held"
            ),
            Attempt::BudgetSpent(missing) => tracing::info!(
                %account_id, %room_id, pages, stored_chunks, ?missing,
                "read receipts name events further back than this worker pages; the room's unread counts stay held"
            ),
            Attempt::Failed(failure, error) => tracing::warn!(
                %account_id, %room_id, pages, stored_chunks, ?failure, error,
                retry_in_secs = retry_in.map(|wait| wait.as_secs()),
                "failed to load the history that a room's read receipts name; will retry"
            ),
            Attempt::Cancelled => return,
        }
    }
}

/// The events that `room`'s receipts name and matrix-sdk does not have in
/// memory: those of the unmatched receipts, and the read position.
async fn missing(room: &Room, cache: &RoomEventCache) -> Result<Vec<OwnedEventId>, PageError> {
    let receipts = room.read_receipts();
    let mut missing: Vec<_> = receipts.pending.iter().cloned().collect();
    if let Some(active) = receipts.latest_active {
        if !crate::engine::in_memory(cache, active.event_id.as_str()).await? {
            missing.push(active.event_id);
        }
    }
    Ok(missing)
}

/// Page `room`'s event cache back until its receipts no longer hold its counts,
/// or only events in `tried` are missing. `loaded` counts what that took.
///
/// `cancel` ends a request in flight, and nothing else: once a page has arrived,
/// it is written to the event cache before this returns.
async fn settle(
    room: &Room,
    gate: &Arc<HomeserverGate>,
    holds: &impl Holds,
    tried: &HashSet<OwnedEventId>,
    cancel: &CancellationToken,
    loaded: &mut Loaded,
) -> Attempt {
    if holds.released(room).await {
        return Attempt::Released;
    }
    let client = room.client();
    // `None` only when the client was built without the event cache, which
    // Axon's builders never do.
    let Some(event_cache) = client.event_cache() else {
        return Attempt::Failed(
            PageFailure::StoreWrite,
            "the event cache is disabled".to_owned(),
        );
    };
    let (cache, _drop_handles) = match event_cache.room(room.room_id()).await {
        Ok(cache) => cache,
        Err(err) => return PageError::Cache(err).into(),
    };
    let pagination = cache.pagination();
    let mut left = match missing(room, &cache).await {
        Ok(left) => left,
        Err(err) => return err.into(),
    };
    while loaded.pages < MAX_PAGES && loaded.stored_chunks < MAX_STORED_CHUNKS {
        if cancel.is_cancelled() {
            return Attempt::Cancelled;
        }
        if !left.is_empty() && left.iter().all(|id| tried.contains(id)) {
            return Attempt::RestTried;
        }
        let page = pagination
            .run_backwards_once_with(PAGE_SIZE, |request| async {
                let answer = gate.call(PAGE_TIMEOUT, send_page(&client, request, PAGE_TIMEOUT));
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(PageError::Cancelled),
                    answer = answer => match answer {
                        Ok(Ok(response)) => Ok(response),
                        Ok(Err(err)) => Err(PageError::Homeserver(err)),
                        Err(_) => Err(PageError::TimedOut),
                    },
                }
            })
            .await;
        let page = match page {
            Ok(page) => page,
            Err(err) => return err.into(),
        };
        if page.from_network {
            loaded.pages += 1;
        } else {
            loaded.stored_chunks += 1;
        }
        if holds.released(room).await {
            return Attempt::Released;
        }
        left = match missing(room, &cache).await {
            Ok(left) => left,
            Err(err) => return err.into(),
        };
        if page.reached_start {
            return Attempt::NotInHistory(left);
        }
    }
    Attempt::BudgetSpent(left)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::Request;
    use axum::response::IntoResponse;
    use axum::{http::StatusCode, Json, Router};
    use matrix_sdk::authentication::matrix::MatrixSession;
    use matrix_sdk::ruma::{room_id, OwnedEventId, RoomId};
    use matrix_sdk::store::RoomLoadSettings;
    use matrix_sdk::{SessionMeta, SessionTokens};
    use matrix_sdk_ui::sync_service::SyncService;
    use serde_json::{json, Value};

    use super::*;

    const ME: &str = "@me:localhost";
    const BOB: &str = "@bob:localhost";

    /// How the homeserver answers `/messages`.
    #[derive(Clone)]
    enum History {
        Page(Value),
        /// Page after page of one message each, `$old` being on this one,
        /// counted from 1.
        Long {
            old_on: usize,
        },
        Error(StatusCode),
        Hang,
    }

    /// The hold as it is when Axon knows nothing about the receipts' events.
    struct WhilePending;

    impl Holds for WhilePending {
        async fn released(&self, room: &Room) -> bool {
            pending(room).is_empty()
        }
    }

    fn room() -> &'static RoomId {
        room_id!("!held:localhost")
    }

    fn message(id: &str, ts: u64) -> Value {
        json!({
            "type": "m.room.message", "event_id": id, "sender": BOB, "origin_server_ts": ts,
            "content": { "msgtype": "m.text", "body": id },
        })
    }

    fn join(user: &str, ts: u64) -> Value {
        json!({
            "type": "m.room.member", "state_key": user, "event_id": format!("$join-{user}"),
            "sender": user, "origin_server_ts": ts, "content": { "membership": "join" },
        })
    }

    /// A client whose room is like the ones in #1313: the user has just joined,
    /// the sync window starts at the join, and the receipt names `$old`, an
    /// older event outside it. Then `$new` arrives. `history` answers the
    /// `/messages` page behind the window. Otherwise as [`client_with`].
    async fn held_client(history: History) -> (Client, SyncService, Arc<AtomicUsize>) {
        let first = json!({
            "rooms": { room().as_str(): {
                "initial": true, "bump_stamp": 1, "limited": true, "prev_batch": "back",
                "required_state": [join(ME, 10), join(BOB, 1)],
                "timeline": [join(ME, 10)],
            } },
            "extensions": receipt("$old"),
        });
        let then = json!({ "rooms": { room().as_str(): {
            "bump_stamp": 2, "timeline": [message("$new", 20)],
        } } });
        let syncs = Syncs::default();
        syncs.push(first);
        syncs.push(then);
        let (client, sync, pages) = client_with(history, syncs).await;
        until("the new message is counted", || unread(&client) > 0).await;
        (client, sync, pages)
    }

    fn receipt(event_id: &str) -> Value {
        json!({ "receipts": { "rooms": { room().as_str(): {
            "type": "m.receipt",
            "content": { event_id: { "m.read": { ME: { "ts": 11 } } } },
        } } } })
    }

    /// matrix-sdk's own count for the room.
    fn unread(client: &Client) -> u64 {
        client
            .get_room(room())
            .map_or(0, |room| room.num_unread_messages())
    }

    /// Room list sync responses still to be served, one per request, and how
    /// many pages of history were asked for.
    #[derive(Clone, Default)]
    struct Syncs(
        Arc<Mutex<std::collections::VecDeque<Value>>>,
        Arc<AtomicUsize>,
    );

    impl Syncs {
        fn push(&self, response: Value) {
            self.0.lock().unwrap().push_back(response);
        }

        fn pages(&self) -> usize {
            self.1.load(Ordering::SeqCst)
        }
    }

    /// A syncing client of a homeserver that serves `syncs`, and answers
    /// `/messages` from `history`. Also returns how many pages were asked for.
    /// The SDK's own retries are on, as in production.
    async fn client_with(
        history: History,
        syncs: Syncs,
    ) -> (Client, SyncService, Arc<AtomicUsize>) {
        let pages = Arc::clone(&syncs.1);
        let position = Arc::new(AtomicUsize::new(0));
        let asked = Arc::clone(&pages);
        let app = Router::new().fallback(move |request: Request| {
            let history = history.clone();
            let asked = Arc::clone(&asked);
            let syncs = syncs.clone();
            let position = Arc::clone(&position);
            async move {
                let path = request.uri().path().to_owned();
                if path.ends_with("/versions") {
                    return Json(json!({ "versions": ["v1.11"] })).into_response();
                }
                if path.ends_with("/messages") {
                    let page = asked.fetch_add(1, Ordering::SeqCst) + 1;
                    return match history {
                        History::Page(page) => Json(page).into_response(),
                        History::Long { old_on } => {
                            let id = if page == old_on {
                                "$old".to_owned()
                            } else {
                                format!("$page-{page}")
                            };
                            Json(json!({
                                "start": "here", "end": format!("behind-{page}"),
                                "chunk": [message(&id, 5)],
                            }))
                            .into_response()
                        }
                        History::Error(status) => {
                            let error = json!({ "errcode": "M_UNKNOWN", "error": "no" });
                            (status, Json(error)).into_response()
                        }
                        History::Hang => std::future::pending().await,
                    };
                }
                if !path.ends_with("/sync") {
                    let error = json!({ "errcode": "M_UNRECOGNIZED", "error": "not served" });
                    return (StatusCode::NOT_FOUND, Json(error)).into_response();
                }
                let body = axum::body::to_bytes(request.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                let mut response = if body["conn_id"] == "encryption" {
                    json!({ "pos": "e" })
                } else {
                    let next = syncs.0.lock().unwrap().pop_front();
                    let mut response = next.unwrap_or_else(|| json!({}));
                    // A repeated position would make the SDK skip the response.
                    let pos = position.fetch_add(1, Ordering::SeqCst) + 1;
                    response["pos"] = json!(pos.to_string());
                    response["lists"] = json!({ "all_rooms": { "count": 1 } });
                    response
                };
                response["txn_id"] = body["txn_id"].clone();
                Json(response).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = Client::builder()
            .homeserver_url(format!("http://{address}"))
            .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
            .build()
            .await
            .unwrap();
        let session = MatrixSession {
            meta: SessionMeta {
                user_id: ME.parse().unwrap(),
                device_id: "MEDEVICE".into(),
            },
            tokens: SessionTokens {
                access_token: "me-token".into(),
                refresh_token: None,
            },
        };
        client
            .matrix_auth()
            .restore_session(session, RoomLoadSettings::default())
            .await
            .unwrap();
        let sync = SyncService::builder(client.clone()).build().await.unwrap();
        sync.start().await;
        (client, sync, pages)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    fn spawn_worker(
        client: &Client,
    ) -> (
        Arc<HeldRooms>,
        CancellationToken,
        tokio::task::JoinHandle<()>,
    ) {
        let held = Arc::new(HeldRooms::default());
        let cancel = CancellationToken::new();
        let worker = tokio::spawn({
            let (client, held, cancel) = (client.clone(), Arc::clone(&held), cancel.clone());
            async move {
                let gate = HomeserverGate::for_test();
                run(
                    &client,
                    &gate,
                    Uuid::new_v4(),
                    &held,
                    &WhilePending,
                    &cancel,
                )
                .await;
            }
        });
        (held, cancel, worker)
    }

    async fn stop(cancel: CancellationToken, worker: tokio::task::JoinHandle<()>) {
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .expect("the worker stops")
            .unwrap();
    }

    async fn attempt(room: &Room, holds: &impl Holds) -> Attempt {
        let gate = HomeserverGate::for_test();
        let mut loaded = Loaded::default();
        settle(
            room,
            &gate,
            holds,
            &HashSet::new(),
            &CancellationToken::new(),
            &mut loaded,
        )
        .await
    }

    fn pending(room: &Room) -> Vec<OwnedEventId> {
        room.read_receipts().pending.iter().cloned().collect()
    }

    /// As the watcher does when it holds a rise.
    fn hold(held: &HeldRooms, room: &Room) {
        let pending: Vec<_> = pending(room).iter().map(ToString::to_string).collect();
        held.hold(room.room_id(), &pending);
    }

    fn strings(ids: &[&str]) -> Vec<String> {
        ids.iter().map(ToString::to_string).collect()
    }

    fn ids(ids: &[&str]) -> Vec<OwnedEventId> {
        ids.iter()
            .map(|id| OwnedEventId::try_from(*id).unwrap())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paging_back_matches_the_receipt_and_keeps_the_count() {
        // A page is newest first. `$before` is read, so it must not count.
        let history = json!({
            "start": "back", "end": "further",
            "chunk": [message("$old", 5), message("$before", 4), join(BOB, 1)],
        });
        let (client, sync, asked) = held_client(History::Page(history)).await;
        let room = client.get_room(room()).unwrap();
        assert_eq!(
            pending(&room),
            ids(&["$old"]),
            "nothing else loads the event"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        let (held, cancel, worker) = spawn_worker(&client);
        hold(&held, &room);
        until("the receipt is matched", || pending(&room).is_empty()).await;

        assert_eq!(room.num_unread_messages(), 1);
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "stops at the receipt's event"
        );
        stop(cancel, worker).await;
        sync.stop().await;
    }

    /// The unread watcher, with the store it writes to and what it publishes.
    struct Watcher {
        store: Store,
        account_id: Uuid,
        frames: tokio::sync::broadcast::Receiver<axon_core::LiveFrame>,
        cancel: CancellationToken,
        task: tokio::task::JoinHandle<()>,
    }

    impl Watcher {
        async fn spawn(client: &Client) -> Self {
            let store = Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
                .await
                .unwrap();
            let user_id = format!("@held-{}:localhost", Uuid::new_v4());
            let account_id = store
                .upsert_account(&user_id, "https://hs.example.org")
                .await
                .unwrap()
                .account_id;
            let (live_tx, frames) = tokio::sync::broadcast::channel(64);
            let cancel = CancellationToken::new();
            let task = tokio::spawn(crate::engine::watch_unread_counts(
                client.clone(),
                HomeserverGate::for_test(),
                store.clone(),
                account_id,
                live_tx,
                cancel.clone(),
                crate::push::PushIngress::off(),
            ));
            Self {
                store,
                account_id,
                frames,
                cancel,
                task,
            }
        }

        async fn stored(&self) -> i64 {
            let counts = self.store.room_unread_counts(self.account_id).await;
            counts
                .unwrap()
                .get(room().as_str())
                .map_or(0, |counts| counts.unread_message_count)
        }

        /// Wait until `count` unread messages are stored. Returns every message
        /// count published since the last call, which a capture does right
        /// after it has stored them.
        async fn until_stored(&mut self, count: u64) -> Vec<u64> {
            let mut published = Vec::new();
            while published.last() != Some(&count) {
                let frame = tokio::time::timeout(Duration::from_secs(10), self.frames.recv());
                match frame.await {
                    Ok(Ok(axon_core::LiveFrame::UnreadCountsChanged(frame))) => {
                        published.push(frame.unread_message_count);
                    }
                    other => panic!("{other:?} after {published:?}, not {count}"),
                }
            }
            assert_eq!(self.stored().await, i64::try_from(count).unwrap());
            published
        }

        async fn stop(self) {
            self.cancel.cancel();
            tokio::time::timeout(Duration::from_secs(5), self.task)
                .await
                .expect("the watcher stops, and its worker with it")
                .unwrap();
        }
    }

    /// A room with 3 unread messages, then a limited sync with a 4th. That sync
    /// unloads the chunk with the read position and the first 3 (#1725), so the
    /// next message makes matrix-sdk count only 2. `history` answers `/messages`
    /// for the gap that the limited sync left.
    async fn room_with_a_gap(history: History) -> (Client, SyncService, Syncs) {
        let (client, sync, syncs, _) = gap_room(history, receipt("$read"), false).await;
        (client, sync, syncs)
    }

    /// [`room_with_a_gap`] with an unread watcher, which has stored the 4.
    async fn unloaded_room(history: History) -> (Client, SyncService, Syncs, Watcher) {
        let (client, sync, syncs, watcher) = gap_room(history, receipt("$read"), true).await;
        let mut watcher = watcher.unwrap();
        watcher.until_stored(4).await;
        (client, sync, syncs, watcher)
    }

    /// [`room_with_a_gap`], in which `$read` is a 5th unread message if
    /// `receipts` does not name it.
    async fn gap_room(
        history: History,
        receipts: Value,
        watch: bool,
    ) -> (Client, SyncService, Syncs, Option<Watcher>) {
        let syncs = Syncs::default();
        syncs.push(json!({
            "rooms": { room().as_str(): {
                "initial": true, "bump_stamp": 1,
                "required_state": [join(ME, 1), join(BOB, 1)],
                "timeline": [
                    message("$read", 2), message("$one", 3), message("$two", 4),
                    message("$three", 5),
                ],
            } },
            "extensions": receipts,
        }));
        let (client, sync, _) = client_with(history, syncs.clone()).await;
        until("the first messages are counted", || unread(&client) >= 3).await;
        let watcher = if watch {
            let mut watcher = Watcher::spawn(&client).await;
            watcher.until_stored(unread(&client)).await;
            Some(watcher)
        } else {
            None
        };
        syncs.push(json!({ "rooms": { room().as_str(): {
            "bump_stamp": 6, "limited": true, "prev_batch": "gap",
            "timeline": [message("$four", 6)],
        } } }));
        (client, sync, syncs, watcher)
    }

    /// `/messages` for the gap in [`room_with_a_gap`]: nothing was missed.
    fn no_gap() -> History {
        History::Page(json!({
            "start": "gap", "end": "further",
            "chunk": [message("$three", 5), message("$two", 4)],
        }))
    }

    fn new_message(id: &str, ts: u64) -> Value {
        json!({ "rooms": { room().as_str(): {
            "bump_stamp": ts, "timeline": [message(id, ts)],
        } } })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_message_after_the_read_position_was_unloaded_raises_the_count() {
        let (_client, sync, syncs, mut watcher) = unloaded_room(no_gap()).await;

        syncs.push(new_message("$five", 7));
        assert_eq!(watcher.until_stored(5).await, [5], "it never dropped");
        watcher.stop().await;
        sync.stop().await;
    }

    /// Here the older chunks cannot be loaded, so the count does not fall. New
    /// messages still raise it, and a read on another client still clears it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_read_lowers_the_count_while_the_older_chunks_are_not_loaded() {
        for history in [History::Error(StatusCode::BAD_GATEWAY), History::Hang] {
            let (client, sync, syncs, mut watcher) = unloaded_room(history).await;

            syncs.push(new_message("$five", 7));
            until("matrix-sdk counts what is in memory", || {
                unread(&client) == 2
            })
            .await;
            tokio::time::sleep(GRACE * 4).await;
            assert_eq!(watcher.stored().await, 4);

            syncs.push(new_message("$six", 8));
            assert_eq!(watcher.until_stored(5).await, [5]);
            syncs.push(new_message("$seven", 9));
            assert_eq!(watcher.until_stored(6).await, [6]);

            syncs.push(json!({ "extensions": receipt("$seven") }));
            assert_eq!(watcher.until_stored(0).await, [0]);
            watcher.stop().await;
            sync.stop().await;
        }
    }

    /// matrix-sdk counts a limited sync before it unloads the older chunks, and
    /// does not count again until the next message.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_limited_sync_while_a_fall_is_held_does_not_lower_the_count() {
        let (client, sync, syncs, mut watcher) =
            unloaded_room(History::Error(StatusCode::BAD_GATEWAY)).await;
        syncs.push(new_message("$five", 7));
        until("matrix-sdk counts what is in memory", || {
            unread(&client) == 2
        })
        .await;
        tokio::time::sleep(GRACE * 4).await;
        for (ts, stored) in [(8, 5), (9, 6), (10, 7)] {
            syncs.push(new_message(&format!("${ts}"), ts));
            assert_eq!(watcher.until_stored(stored).await, [stored]);
        }

        syncs.push(json!({ "rooms": { room().as_str(): {
            "bump_stamp": 11, "limited": true, "prev_batch": "gap",
            "timeline": [message("$limited", 11)],
        } } }));
        until("the limited sync is counted", || unread(&client) == 6).await;
        tokio::time::sleep(GRACE * 4).await;
        syncs.push(new_message("$after", 12));
        until("the older events are left out", || unread(&client) == 2).await;
        tokio::time::sleep(GRACE * 4).await;
        syncs.push(new_message("$last", 13));
        assert_eq!(watcher.until_stored(8).await, [8], "it never dropped");

        syncs.push(json!({ "extensions": receipt("$last") }));
        assert_eq!(watcher.until_stored(0).await, [0]);
        watcher.stop().await;
        sync.stop().await;
    }

    /// With no receipt there is nothing to load, so only a read ends the hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn new_messages_raise_the_count_of_a_room_that_was_never_read() {
        let (client, sync, syncs, watcher) = gap_room(no_gap(), json!({}), true).await;
        let mut watcher = watcher.unwrap();
        watcher.until_stored(5).await;

        syncs.push(new_message("$five", 7));
        until("matrix-sdk counts what is in memory", || {
            unread(&client) == 2
        })
        .await;
        syncs.push(new_message("$six", 8));
        assert_eq!(watcher.until_stored(6).await, [6]);
        syncs.push(new_message("$seven", 9));
        assert_eq!(watcher.until_stored(7).await, [7]);
        assert_eq!(syncs.pages(), 0);

        syncs.push(json!({ "extensions": receipt("$seven") }));
        assert_eq!(watcher.until_stored(0).await, [0]);
        watcher.stop().await;
        sync.stop().await;
    }

    /// A mention raises the highlight count above the stored one while the other
    /// counts are below theirs. Beside a receipt that has not been found, only
    /// what is new after the hold began is known to be unread.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_mention_is_counted_while_a_fall_is_held() {
        for (receipts, highlights) in [(json!({}), 2), (receipt("$unknown"), 1)] {
            let (client, sync, syncs, mut watcher) =
                unloaded_room(History::Error(StatusCode::BAD_GATEWAY)).await;
            let mention = |id: &str, ts| {
                let mut response = new_message(id, ts);
                response["rooms"][room().as_str()]["timeline"][0]["content"]["m.mentions"] =
                    json!({ "user_ids": [ME] });
                response
            };

            let mut response = mention("$five", 7);
            response["extensions"] = receipts;
            syncs.push(response);
            until("matrix-sdk counts what is in memory", || {
                unread(&client) == 2
            })
            .await;
            tokio::time::sleep(GRACE * 4).await;
            syncs.push(mention("$six", 8));
            watcher.until_stored(5).await;

            let counts = watcher.store.room_unread_counts(watcher.account_id).await;
            assert_eq!(counts.unwrap()[room().as_str()].highlight_count, highlights);
            watcher.stop().await;
            sync.stop().await;
        }
    }

    /// The other client did not read to the end, and stopped at an event in an
    /// older chunk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_read_up_to_an_unloaded_event_lowers_the_count_to_what_is_left() {
        let (client, sync, syncs, mut watcher) = unloaded_room(no_gap()).await;

        let mut response = new_message("$five", 7);
        response["extensions"] = receipt("$two");
        syncs.push(response);
        assert_eq!(watcher.until_stored(3).await, [3]);
        assert_eq!(unread(&client), 3);
        watcher.stop().await;
        sync.stop().await;
    }

    /// A receipt whose event is nowhere to be found does not end the hold: the
    /// read position can still be loaded, each time it is unloaded. The receipt
    /// is not looked for again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_receipt_that_cannot_be_found_does_not_let_the_count_fall() {
        let (client, sync, syncs, mut watcher) = unloaded_room(no_gap()).await;

        let mut response = new_message("$five", 7);
        response["extensions"] = receipt("$unknown");
        syncs.push(response);
        // From the read position 5 are unread. That is a rise, which the unknown
        // receipt holds.
        until("the older chunks are loaded", || unread(&client) == 5).await;
        tokio::time::sleep(GRACE * 4).await;
        let before = syncs.pages();

        // A limited sync unloads them again.
        syncs.push(json!({ "rooms": { room().as_str(): {
            "bump_stamp": 8, "limited": true, "prev_batch": "gap",
            "timeline": [message("$six", 8)],
        } } }));
        until("the limited sync is counted", || unread(&client) == 6).await;
        syncs.push(new_message("$seven", 9));
        until("the read position is loaded again", || unread(&client) == 7).await;
        tokio::time::sleep(GRACE * 4).await;
        assert_eq!(syncs.pages(), before + 1, "for the new gap");
        assert_eq!(watcher.stored().await, 4);

        syncs.push(json!({ "extensions": receipt("$seven") }));
        assert_eq!(watcher.until_stored(0).await, [0], "it never fell before");
        watcher.stop().await;
        sync.stop().await;
    }

    /// The same when the newest chunk alone holds more unread messages than are
    /// stored. That is a rise, and the unknown receipt holds it, but only with
    /// the read position in memory can the receipt be proved stale.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn a_held_rise_loads_the_read_position_again() {
        let (client, sync, syncs, mut watcher) = unloaded_room(no_gap()).await;
        let mut response = new_message("$five", 7);
        response["extensions"] = receipt("$unknown");
        syncs.push(response);
        until("the older chunks are loaded", || unread(&client) == 5).await;
        tokio::time::sleep(GRACE * 4).await;

        let newest: Vec<_> = (8..13).map(|n| message(&format!("${n}"), n)).collect();
        syncs.push(json!({ "rooms": { room().as_str(): {
            "bump_stamp": 12, "limited": true, "prev_batch": "gap", "timeline": newest,
        } } }));
        until("the limited sync is counted", || unread(&client) == 10).await;
        syncs.push(new_message("$last", 13));
        until("the read position is loaded again", || {
            unread(&client) == 11
        })
        .await;

        syncs.push(json!({ "extensions": receipt("$last") }));
        watcher.until_stored(0).await;
        watcher.stop().await;
        sync.stop().await;
    }

    /// An attempt that ends early must not mark a read position it did load as
    /// one that cannot be, or it would not be loaded the next time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_read_position_is_missing_only_while_it_is_unloaded() {
        struct Never;
        impl Holds for Never {
            async fn released(&self, _: &Room) -> bool {
                false
            }
        }
        let (client, sync, syncs) = room_with_a_gap(no_gap()).await;
        until("the limited sync is counted", || unread(&client) == 4).await;
        syncs.push(new_message("$five", 7));
        until("matrix-sdk counts what is in memory", || {
            unread(&client) == 2
        })
        .await;
        let room = client.get_room(room()).unwrap();
        let event_cache = client.event_cache().unwrap();
        let (cache, _handles) = event_cache.room(room.room_id()).await.unwrap();

        let before = missing(&room, &cache).await.ok().unwrap();
        assert_eq!(before, ids(&["$read"]));
        assert_eq!(
            attempt(&room, &Never).await,
            Attempt::NotInHistory(ids(&[]))
        );
        assert_eq!(unread(&client), 5);
        sync.stop().await;
    }

    /// The whole path: the watcher holds the count, because Axon does not have
    /// the receipt's event either, and still ends up storing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn the_unread_watcher_stores_a_count_it_first_held() {
        let history = json!({ "start": "back", "end": "further", "chunk": [message("$old", 5)] });
        let (client, sync, _) = held_client(History::Page(history)).await;

        let mut watcher = Watcher::spawn(&client).await;
        watcher.until_stored(1).await;
        watcher.stop().await;
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_the_history_lacks_is_tried_once() {
        // No `end`: this is the start of the room.
        let history = json!({ "start": "back", "chunk": [message("$before", 4)] });
        let (client, sync, asked) = held_client(History::Page(history)).await;
        let room = client.get_room(room()).unwrap();
        let held = HeldRooms::default();

        let attempt = attempt(&room, &WhilePending).await;
        assert_eq!(attempt, Attempt::NotInHistory(ids(&["$old"])));
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        hold(&held, &room);
        held.record(room.room_id().to_owned(), &attempt);
        assert_eq!(held.take(), None, "nor one queued during the attempt");
        hold(&held, &room);
        assert_eq!(held.take(), None, "the same receipt is not tried again");
        held.hold(room.room_id(), &strings(&["$old", "$other"]));
        assert!(held.take().is_some(), "a receipt not tried yet is");
        sync.stop().await;
    }

    /// The watcher releases a count once the receipts are provably stale, which
    /// can be long before they are matched (#507).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paging_stops_once_the_hold_has_ended() {
        /// Released once a page has been loaded.
        struct OnePage(Arc<AtomicUsize>);
        impl Holds for OnePage {
            async fn released(&self, _: &Room) -> bool {
                self.0.load(Ordering::SeqCst) > 0
            }
        }
        let history =
            json!({ "start": "back", "end": "further", "chunk": [message("$before", 4)] });
        let (client, sync, asked) = held_client(History::Page(history)).await;
        let room = client.get_room(room()).unwrap();

        let ended = attempt(&room, &OnePage(Arc::clone(&asked))).await;
        assert_eq!(ended, Attempt::Released);
        assert_eq!(pending(&room), ids(&["$old"]), "still unmatched");
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        let ended = attempt(&room, &OnePage(Arc::clone(&asked))).await;
        assert_eq!(ended, Attempt::Released);
        assert_eq!(asked.load(Ordering::SeqCst), 1, "nothing left to load");
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn running_out_of_pages_is_not_the_end_of_the_history() {
        // The same page again and again would be a duplicate, which ends the
        // paging, so there is nothing on it.
        let history = json!({ "start": "back", "end": "further", "chunk": [] });
        let (client, sync, asked) = held_client(History::Page(history)).await;
        let room = client.get_room(room()).unwrap();

        assert_eq!(
            attempt(&room, &WhilePending).await,
            Attempt::BudgetSpent(ids(&["$old"]))
        );
        assert_eq!(asked.load(Ordering::SeqCst), MAX_PAGES);
        sync.stop().await;
    }

    /// Leave only the newest chunk of the room in memory, as a restart does.
    async fn unload(room: &Room) {
        let client = room.client();
        let (cache, _handles) = client
            .event_cache()
            .unwrap()
            .room(room.room_id())
            .await
            .unwrap();
        // The cache does this when its last subscriber goes.
        drop(cache.subscribe().await.unwrap());
        tokio::time::timeout(Duration::from_secs(10), async {
            // The newest chunk is the sync window: the join and `$new`.
            while cache.events().await.unwrap().len() > 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the older chunks are unloaded");
    }

    /// Chunks an earlier attempt stored send no request, so they must not keep
    /// the next attempt from reaching further back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_chunks_do_not_use_up_the_pages() {
        let old_on = MAX_PAGES + 5;
        let (client, sync, asked) = held_client(History::Long { old_on }).await;
        let room = client.get_room(room()).unwrap();

        let ended = attempt(&room, &WhilePending).await;
        assert_eq!(ended, Attempt::BudgetSpent(ids(&["$old"])));
        assert_eq!(asked.load(Ordering::SeqCst), MAX_PAGES);

        unload(&room).await;
        assert_eq!(attempt(&room, &WhilePending).await, Attempt::Released);
        assert_eq!(asked.load(Ordering::SeqCst), old_on);
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_already_given_up_on_is_not_paged_for() {
        let (client, sync, asked) = held_client(History::Long { old_on: usize::MAX }).await;
        let room = client.get_room(room()).unwrap();
        let held = HeldRooms::default();
        let ended = attempt(&room, &WhilePending).await;
        assert_eq!(ended, Attempt::BudgetSpent(ids(&["$old"])));
        held.record(room.room_id().to_owned(), &ended);

        let ended = settle(
            &room,
            &HomeserverGate::for_test(),
            &WhilePending,
            &held.tried(room.room_id()),
            &CancellationToken::new(),
            &mut Loaded::default(),
        )
        .await;
        assert_eq!(ended, Attempt::RestTried);
        assert_eq!(asked.load(Ordering::SeqCst), MAX_PAGES, "no more pages");
        held.record(room.room_id().to_owned(), &ended);
        hold(&held, &room);
        assert_eq!(held.take(), None, "it stays given up on");
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stored_chunks_are_bounded_too() {
        let (client, sync, asked) = held_client(History::Long { old_on: usize::MAX }).await;
        let room = client.get_room(room()).unwrap();
        while asked.load(Ordering::SeqCst) <= MAX_STORED_CHUNKS {
            attempt(&room, &WhilePending).await;
        }
        let before = asked.load(Ordering::SeqCst);

        unload(&room).await;
        let mut loaded = Loaded::default();
        let ended = settle(
            &room,
            &HomeserverGate::for_test(),
            &WhilePending,
            &HashSet::new(),
            &CancellationToken::new(),
            &mut loaded,
        )
        .await;
        assert_eq!(ended, Attempt::BudgetSpent(ids(&["$old"])));
        let bound = Loaded {
            pages: 0,
            stored_chunks: MAX_STORED_CHUNKS,
        };
        assert_eq!(loaded, bound);
        assert_eq!(asked.load(Ordering::SeqCst), before);
        sync.stop().await;
    }

    /// matrix-sdk retries a 5xx for up to 15 minutes by default, and its own
    /// pagination keeps doing so after the caller has gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_page_is_sent_once() {
        for (status, failure) in [
            (StatusCode::BAD_GATEWAY, PageFailure::Retryable),
            (StatusCode::FORBIDDEN, PageFailure::Inaccessible),
        ] {
            let (client, sync, asked) = held_client(History::Error(status)).await;
            let room = client.get_room(room()).unwrap();

            let ended = attempt(&room, &WhilePending).await;
            assert!(
                matches!(&ended, Attempt::Failed(as_, _) if *as_ == failure),
                "{ended:?}"
            );
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(asked.load(Ordering::SeqCst), 1, "{status}");
            sync.stop().await;
        }
    }

    /// Nothing of a stopped run may still talk to the homeserver.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_ends_the_request_in_flight() {
        let (client, sync, asked) = held_client(History::Hang).await;
        let room = client.get_room(room()).unwrap();
        let (held, cancel, worker) = spawn_worker(&client);
        hold(&held, &room);
        until("the page is asked for", || {
            asked.load(Ordering::SeqCst) == 1
        })
        .await;

        stop(cancel, worker).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // The room can be paged again: no half-done pagination is left behind.
        let (_, cancel, worker) = {
            let (held, cancel, worker) = spawn_worker(&client);
            hold(&held, &room);
            (held, cancel, worker)
        };
        until("the page is asked for again", || {
            asked.load(Ordering::SeqCst) == 2
        })
        .await;
        stop(cancel, worker).await;
        sync.stop().await;
    }

    /// After the startup sweep many rooms can wait at once.
    #[tokio::test(start_paused = true)]
    async fn rooms_are_served_oldest_first_and_wait_once() {
        const STEP: Duration = Duration::from_millis(1);
        let held = HeldRooms::default();
        let old = strings(&["$old"]);
        let rooms: Vec<OwnedRoomId> = (0..20)
            .map(|n| OwnedRoomId::try_from(format!("!room-{n}:localhost")).unwrap())
            .collect();
        for room_id in &rooms {
            held.hold(room_id, &old);
            tokio::time::advance(STEP).await;
        }
        held.hold(&rooms[0], &old);
        tokio::time::advance(GRACE).await;

        let start = Instant::now();
        for room_id in &rooms {
            assert_eq!(held.next().await, *room_id);
        }
        assert_eq!(start.elapsed(), Duration::ZERO, "all have waited already");

        held.hold(&rooms[0], &old);
        held.next().await;
        assert!(start.elapsed() >= GRACE, "a room just queued has not");
    }

    /// The waits are backfill's (ADR 0121, ADR 0122): after a timeout never
    /// shorter than the gate holds its slot.
    #[tokio::test(start_paused = true)]
    async fn a_failed_room_waits_longer_each_time() {
        const MINUTE: Duration = Duration::from_secs(60);
        let held = HeldRooms::default();
        let old = strings(&["$old"]);
        let fail = |failure| {
            held.record(room().to_owned(), &Attempt::Failed(failure, String::new()))
                .expect("a failed room waits")
        };

        for minutes in [15, 30, 60, 60] {
            let wait = fail(PageFailure::TimedOut);
            assert_eq!(wait, minutes * MINUTE);
            assert!(wait >= crate::homeserver_gate::TIMEOUT_HOLD);
            tokio::time::advance(wait - Duration::from_secs(1)).await;
            held.hold(room(), &old);
            assert_eq!(held.take(), None, "too soon");
            tokio::time::advance(Duration::from_secs(1)).await;
            held.hold(room(), &old);
            let (taken, _) = held.take().expect("long enough");
            assert_eq!(taken, room());
        }
        assert_eq!(fail(PageFailure::TimedOut), 24 * 60 * MINUTE, "parked");

        held.record(room().to_owned(), &Attempt::Released);
        assert_eq!(fail(PageFailure::Retryable), MINUTE, "starts over");
        held.record(room().to_owned(), &Attempt::Released);
        assert_eq!(fail(PageFailure::Inaccessible), 24 * 60 * MINUTE);
    }
}
