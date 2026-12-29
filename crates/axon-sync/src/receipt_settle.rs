//! Load the events that a held room's read receipts name (issue #1313,
//! ADR 0070).
//!
//! matrix-sdk can match a read receipt only to an event in the room's event
//! cache. One it cannot match stays in `ReadReceipts::pending`, and while it is
//! there Axon holds every rise in the room's unread counts unless it can prove
//! the receipt stale (`engine::pending_receipts_stale`). Nothing else loads the
//! missing event: Axon's history backfill bypasses the event cache. So a room
//! whose receipt cannot be proved stale would show 0 unread for good.
//!
//! This worker pages such a room back until its receipts match. matrix-sdk
//! recounts after every page, in the homeserver's order, and the room update it
//! then sends makes the unread watcher write the counts. The worker itself
//! writes nothing.
//!
//! Every page waits for the homeserver load gate (ADR 0122), although pages the
//! event cache already has on disk do not reach the homeserver.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use matrix_sdk::event_cache::EventCacheError;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId};
use matrix_sdk::{Client, Room};
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use crate::homeserver_gate::{Caller, GateError, HomeserverGate, Outcome};

/// Events per page.
const PAGE_SIZE: u16 = 50;

/// Pages per attempt. The events wanted are normally just behind the first sync
/// window, and each page loaded here stays in the event cache.
const MAX_PAGES: usize = 10;

/// Bound on one page, including matrix-sdk's own retries.
const PAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a room waits after a failed page. The unread re-sweep queues it
/// again after that, if its counts are still held.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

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
    waiting: HashSet<OwnedRoomId>,
    /// Receipts an attempt could not match. Trying them again would load the
    /// same history.
    unmatched: HashMap<OwnedRoomId, HashSet<OwnedEventId>>,
    retry_at: HashMap<OwnedRoomId, Instant>,
}

impl HeldRooms {
    /// Queue `room`, unless an attempt on the same receipts has already ended.
    pub(crate) fn hold(&self, room: &Room) {
        self.queue(room.room_id().to_owned(), &pending(room));
    }

    fn queue(&self, room_id: OwnedRoomId, pending: &[OwnedEventId]) {
        let mut state = self.lock();
        let hopeless = state
            .unmatched
            .get(&room_id)
            .is_some_and(|tried| pending.iter().all(|id| tried.contains(id)));
        let too_soon = state
            .retry_at
            .get(&room_id)
            .is_some_and(|at| Instant::now() < *at);
        if !hopeless && !too_soon && state.waiting.insert(room_id) {
            drop(state);
            self.wake.notify_one();
        }
    }

    fn take(&self) -> Option<OwnedRoomId> {
        let mut state = self.lock();
        let room_id = state.waiting.iter().next().cloned()?;
        state.waiting.remove(&room_id);
        Some(room_id)
    }

    async fn next(&self) -> OwnedRoomId {
        loop {
            // `notify_one` keeps a wake that arrives between these two lines.
            if let Some(room_id) = self.take() {
                return room_id;
            }
            self.wake.notified().await;
        }
    }

    fn record(&self, room_id: OwnedRoomId, attempt: &Attempt) {
        let mut state = self.lock();
        // Queued again while it was being paged: this attempt answers that too.
        // A newer receipt is queued by the next capture or re-sweep.
        state.waiting.remove(&room_id);
        state.retry_at.remove(&room_id);
        match attempt {
            Attempt::Matched => {
                state.unmatched.remove(&room_id);
            }
            Attempt::Unmatched(pending) => {
                state
                    .unmatched
                    .insert(room_id, pending.iter().cloned().collect());
            }
            Attempt::Failed(_) => {
                state.retry_at.insert(room_id, Instant::now() + RETRY_AFTER);
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("held-rooms lock")
    }
}

/// How one room's attempt ended.
#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    /// matrix-sdk matched every receipt.
    Matched,
    /// The room's history, or the page budget, ran out first.
    Unmatched(Vec<OwnedEventId>),
    /// A page failed.
    Failed(String),
}

/// Settle held rooms one at a time. Never returns; drop it to stop.
pub(crate) async fn run(
    client: Client,
    gate: Arc<HomeserverGate>,
    account_id: Uuid,
    held: Arc<HeldRooms>,
) -> Infallible {
    loop {
        let room_id = held.next().await;
        tokio::time::sleep(GRACE).await;
        let Some(room) = client.get_room(&room_id) else {
            continue;
        };
        if pending(&room).is_empty() {
            continue;
        }
        let mut pages = 0;
        let attempt = settle(&room, &gate, &mut pages).await;
        match &attempt {
            Attempt::Matched => tracing::info!(
                %account_id, %room_id, pages,
                "matched the read receipts that were holding this room's unread counts"
            ),
            Attempt::Unmatched(pending) => tracing::info!(
                %account_id, %room_id, pages, ?pending,
                "read receipts name events not found in the room's history; its unread counts can only fall"
            ),
            Attempt::Failed(error) => tracing::warn!(
                %account_id, %room_id, pages, error,
                "failed to load the history that a room's read receipts name; will retry"
            ),
        }
        held.record(room_id, &attempt);
    }
}

fn pending(room: &Room) -> Vec<OwnedEventId> {
    room.read_receipts().pending.iter().cloned().collect()
}

/// Page `room`'s event cache back until no receipt is unmatched. `pages` counts
/// the pages loaded.
async fn settle(room: &Room, gate: &Arc<HomeserverGate>, pages: &mut usize) -> Attempt {
    let client = room.client();
    // `None` only when the client was built without the event cache, which
    // Axon's builders never do.
    let Some(event_cache) = client.event_cache() else {
        return Attempt::Failed("the event cache is disabled".to_owned());
    };
    let (cache, _drop_handles) = match event_cache.room(room.room_id()).await {
        Ok(cache) => cache,
        Err(err) => return Attempt::Failed(err.to_string()),
    };
    let pagination = cache.pagination();
    while *pages < MAX_PAGES && !pending(room).is_empty() {
        let page = gate
            .call_classified(
                Caller::Background,
                PAGE_TIMEOUT,
                pagination.run_backwards_once(PAGE_SIZE),
                |result| match result {
                    Err(_) => Outcome::TimedOut,
                    Ok(Ok(page)) if page.from_network => Outcome::Success,
                    Ok(Ok(_)) => Outcome::Local,
                    Ok(Err(EventCacheError::PaginationError(err))) => err.outcome(),
                    Ok(Err(_)) => Outcome::Local,
                },
            )
            .await;
        match page {
            Err(_) => return Attempt::Failed("timed out".to_owned()),
            Ok(Err(err)) => return Attempt::Failed(err.to_string()),
            Ok(Ok(page)) => {
                *pages += 1;
                if page.reached_start {
                    break;
                }
            }
        }
    }
    let pending = pending(room);
    if pending.is_empty() {
        Attempt::Matched
    } else {
        Attempt::Unmatched(pending)
    }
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
    /// `/messages` page behind the window. Also returns how many were asked for.
    async fn held_client(history: (StatusCode, Value)) -> (Client, SyncService, Arc<AtomicUsize>) {
        let pages = Arc::new(AtomicUsize::new(0));
        let asked = Arc::clone(&pages);
        let app = Router::new().fallback(move |request: Request| {
            let history = history.clone();
            let asked = Arc::clone(&asked);
            async move {
                let path = request.uri().path().to_owned();
                let query = request.uri().query().unwrap_or_default().to_owned();
                if path.ends_with("/versions") {
                    return Json(json!({ "versions": ["v1.11"] })).into_response();
                }
                if path.ends_with("/messages") {
                    asked.fetch_add(1, Ordering::SeqCst);
                    return (history.0, Json(history.1)).into_response();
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
                let list = json!({ "all_rooms": { "count": 1 } });
                let mut response = if body["conn_id"] == "encryption" {
                    json!({ "pos": "e" })
                } else if !query.contains("pos=") {
                    json!({
                        "pos": "1", "lists": list,
                        "rooms": { room().as_str(): {
                            "initial": true, "bump_stamp": 1, "limited": true, "prev_batch": "back",
                            "required_state": [join(ME, 10), join(BOB, 1)],
                            "timeline": [join(ME, 10)],
                        } },
                        "extensions": { "receipts": { "rooms": { room().as_str(): {
                            "type": "m.receipt",
                            "content": { "$old": { "m.read": { ME: { "ts": 11 } } } },
                        } } } },
                    })
                } else if query.contains("pos=1") {
                    json!({
                        "pos": "2", "lists": list,
                        "rooms": { room().as_str(): {
                            "bump_stamp": 2, "timeline": [message("$new", 20)],
                        } },
                    })
                } else {
                    json!({ "pos": "2" })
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
            .request_config(matrix_sdk::config::RequestConfig::new().disable_retry())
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
        until("the new message is counted", || {
            client
                .get_room(room())
                .is_some_and(|room| room.num_unread_messages() > 0)
        })
        .await;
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
        let (client, sync, asked) = held_client((StatusCode::OK, history)).await;
        let room = client.get_room(room()).unwrap();
        assert_eq!(
            pending(&room),
            ids(&["$old"]),
            "nothing else loads the event"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        let held = Arc::new(HeldRooms::default());
        let worker = tokio::spawn(run(
            client.clone(),
            HomeserverGate::for_test(),
            Uuid::new_v4(),
            Arc::clone(&held),
        ));
        held.hold(&room);
        until("the receipt is matched", || pending(&room).is_empty()).await;

        assert_eq!(room.num_unread_messages(), 1);
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "stops at the receipt's event"
        );
        worker.abort();
        sync.stop().await;
    }

    /// The whole path: the watcher holds the count, because Axon does not have
    /// the receipt's event either, and still ends up storing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires Postgres"]
    async fn the_unread_watcher_stores_a_count_it_first_held() {
        let store = axon_store::Store::connect(&std::env::var("DATABASE_URL").unwrap(), 5)
            .await
            .unwrap();
        let user_id = format!("@held-{}:localhost", Uuid::new_v4());
        let account_id = store
            .upsert_account(&user_id, "https://hs.example.org")
            .await
            .unwrap()
            .account_id;
        let history = json!({ "start": "back", "end": "further", "chunk": [message("$old", 5)] });
        let (client, sync, _) = held_client((StatusCode::OK, history)).await;

        let cancel = tokio_util::sync::CancellationToken::new();
        let watcher = tokio::spawn(crate::engine::watch_unread_counts(
            client,
            HomeserverGate::for_test(),
            store.clone(),
            account_id,
            tokio::sync::broadcast::channel(8).0,
            cancel.clone(),
            crate::push::PushIngress::off(),
        ));
        let stored = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let counts = store.room_unread_counts(account_id).await.unwrap();
                match counts.get(room().as_str()) {
                    Some(counts) if counts.unread_message_count > 0 => return *counts,
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await
        .expect("the held count is stored");
        assert_eq!(stored.unread_message_count, 1);

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), watcher)
            .await
            .expect("the watcher stops, and its worker with it")
            .unwrap();
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_the_history_lacks_is_tried_once() {
        // No `end`: this is the start of the room.
        let history = json!({ "start": "back", "chunk": [message("$before", 4)] });
        let (client, sync, asked) = held_client((StatusCode::OK, history)).await;
        let room = client.get_room(room()).unwrap();
        let held = HeldRooms::default();

        let attempt = settle(&room, &HomeserverGate::for_test(), &mut 0).await;
        assert_eq!(attempt, Attempt::Unmatched(ids(&["$old"])));
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        held.hold(&room);
        held.record(room.room_id().to_owned(), &attempt);
        assert_eq!(held.take(), None, "nor one queued during the attempt");
        held.hold(&room);
        assert_eq!(held.take(), None, "the same receipt is not tried again");
        held.queue(room.room_id().to_owned(), &ids(&["$old", "$other"]));
        assert!(held.take().is_some(), "a receipt not tried yet is");
        sync.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_page_is_retried_later() {
        let error = json!({ "errcode": "M_FORBIDDEN", "error": "no" });
        let (client, sync, _) = held_client((StatusCode::FORBIDDEN, error)).await;
        let room = client.get_room(room()).unwrap();

        let attempt = settle(&room, &HomeserverGate::for_test(), &mut 0).await;
        assert!(matches!(attempt, Attempt::Failed(_)), "{attempt:?}");
        sync.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_room_waits_before_it_is_queued_again() {
        let held = HeldRooms::default();
        let pending = ids(&["$old"]);
        held.record(room().to_owned(), &Attempt::Failed("no".to_owned()));

        held.queue(room().to_owned(), &pending);
        assert_eq!(held.take(), None);
        tokio::time::advance(RETRY_AFTER).await;
        held.queue(room().to_owned(), &pending);
        assert_eq!(held.take().as_deref(), Some(room()));
    }
}
