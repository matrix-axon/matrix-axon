//! Ephemeral, homeserver-facing outbound signals: read receipts (ADR 0067) and
//! typing notices (ADR 0068, M19a).
//!
//! Both route through the [`EphemeralSender`] port (injected via `AppState`),
//! separate from [`MessageSender`](crate::sender::MessageSender) because
//! callers treat them as best-effort — a client fire-and-forgets these from its
//! existing read-marker/typing debounce and never surfaces a failure as a
//! user-facing error. Server-side, failures still map to real HTTP statuses
//! like any other mutation; it's the client's choice not to await or surface
//! them that makes the feature best-effort, not the server hiding them.
//!
//! Precisely *because* no client surfaces these failures, both handlers log a
//! structured success/failure line — the same shape ADR 0068's M19b+ routes
//! use. A read receipt that never reaches the homeserver is otherwise
//! completely silent, and it presents as a room that will not stop showing
//! unread: the count is derived from receipt state (ADR 0070), so a failed send
//! and a successful one are indistinguishable from the outside.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use futures_util::StreamExt;
use tracing::Instrument;
use uuid::Uuid;

use crate::dto::{MarkRoomReadResultDto, MarkRoomsReadRequest, ReadReceiptRequest, TypingRequest};
use crate::extract::{Json, Path};
use crate::response::{ApiError, ApiResponse};
use crate::routes::rooms::dedupe_rooms;
use crate::sender::{EphemeralSender, SendError};

/// Most rooms one `POST /v1/rooms/read` may name; a client with more splits
/// them.
const MAX_MARK_READ_ROOMS: usize = 100;

/// Body cap for `POST /v1/rooms/read`: a hundred refs with room ids at Matrix's
/// 255-byte limit, and room to spare.
pub(crate) const MARK_READ_MAX_BODY_BYTES: usize = 64 * 1024;

/// Receipts one `POST /v1/rooms/read` has on the wire at once. Each is one
/// homeserver write, so a hundred rooms must not arrive together.
const MARK_READ_CONCURRENCY: usize = 8;

/// How long one `POST /v1/rooms/read` runs in all. Each receipt also has its
/// own timeout, but a homeserver that has stopped answering would spend that
/// once per [`MARK_READ_CONCURRENCY`] rooms.
const MARK_READ_DEADLINE: Duration = Duration::from_secs(30);

/// Least time a receipt is given: a room whose turn comes later than this
/// before the deadline is not started. One that runs out of time is reported to
/// the homeserver gate as a homeserver that does not answer (ADR 0122), and a
/// shorter wait would not show that. Typing notices get the same by default.
const MARK_READ_MIN_TIME: Duration = Duration::from_secs(10);

/// Mark a room read
///
/// Mark a room read: sets both the public read receipt and the private
/// fully-read marker in one homeserver call.
///
/// `event_id` is sent to the homeserver **verbatim**. A receipt is interpreted
/// in arrival order while every axon read surface sorts by `origin_ts`, and the
/// two disagree for backfilled events — so the client must name the event with
/// the greatest `arrival_order` among those it has displayed (ADR 0089). Only
/// the client knows what it displayed, so only the client can choose it: this
/// route does not resolve, substitute, or second-guess the id it is given.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/read",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = ReadReceiptRequest,
    responses(
        (status = 200, description = "Receipt sent", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "ephemeral",
)]
pub async fn send_read_receipt(
    State(ephemeral): State<Arc<dyn EphemeralSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<ReadReceiptRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match ephemeral
        .send_read_receipt(account_id, &room_id, &req.event_id)
        .await
    {
        Ok(()) => {
            tracing::debug!(
                account_id = %account_id,
                room_id = %room_id,
                event_id = %req.event_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                "ephemeral: read receipt sent"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            // `warn`, not `debug`: this is the failure that reads to a user as
            // "this room will not stop showing unread", and no client will ever
            // report it.
            tracing::warn!(
                account_id = %account_id,
                room_id = %room_id,
                event_id = %req.event_id,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "ephemeral: read receipt failed"
            );
            Err(err.into())
        }
    }
}

/// Mark many rooms read
///
/// Mark up to 100 rooms read without opening them, for a user who asks to
/// clear their unread rooms. Each room gets the public read receipt and the
/// private fully-read marker, as from `POST …/rooms/{room_id}/read`.
///
/// Unlike that route, the client names no event: the server uses the newest
/// one it holds, so everything in the room when the request is handled is
/// marked read, displayed or not (ADR 0153). Send only rooms the user asked to
/// clear.
///
/// Rooms succeed or fail one by one, in request order, and a room named twice
/// is answered once. The request answers within about 30 seconds; rooms not
/// finished by then report `gateway_timeout`. It keeps going if the client
/// disconnects.
#[utoipa::path(
    post,
    path = "/v1/rooms/read",
    request_body = MarkRoomsReadRequest,
    responses(
        (status = 200, description = "One result per room, in request order", body = ApiResponse<Vec<MarkRoomReadResultDto>>),
        (status = 400, description = "More than 100 rooms, or a malformed body", body = crate::response::ErrorResponse),
        (status = 413, description = "The body is larger than 64 KiB", body = crate::response::ErrorResponse),
    ),
    tag = "ephemeral",
)]
pub async fn mark_rooms_read(
    State(ephemeral): State<Arc<dyn EphemeralSender>>,
    Json(req): Json<MarkRoomsReadRequest>,
) -> Result<ApiResponse<Vec<MarkRoomReadResultDto>>, ApiError> {
    let rooms = dedupe_rooms(req.rooms, MAX_MARK_READ_ROOMS)?;
    // A task of its own: a phone suspended after the tap drops the request, and
    // the rooms it asked for should still be cleared. It logs under the
    // request's span.
    let results = tokio::spawn(mark_each_read(ephemeral, rooms).in_current_span())
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "ephemeral: marking rooms read did not finish");
            ApiError::internal()
        })?;
    Ok(ApiResponse::new(results))
}

/// Mark each room read, [`MARK_READ_CONCURRENCY`] at a time, for at most
/// [`MARK_READ_DEADLINE`]. One result per room, in the order given.
async fn mark_each_read(
    ephemeral: Arc<dyn EphemeralSender>,
    rooms: Vec<(Uuid, String)>,
) -> Vec<MarkRoomReadResultDto> {
    let started_at = Instant::now();
    let deadline = tokio::time::Instant::now() + MARK_READ_DEADLINE;
    let mut results: Vec<(usize, MarkRoomReadResultDto)> = futures_util::stream::iter(rooms)
        .enumerate()
        .map(|(index, (account_id, room_id))| {
            let ephemeral = ephemeral.clone();
            async move {
                let time_left = deadline.saturating_duration_since(tokio::time::Instant::now());
                // The port does the timing out. A timeout here would drop the
                // call before it reached the homeserver gate.
                let sent = if time_left < MARK_READ_MIN_TIME {
                    Err(not_started())
                } else {
                    ephemeral
                        .mark_room_read(account_id, &room_id, time_left)
                        .await
                };
                (index, mark_read_result(account_id, room_id, sent))
            }
        })
        // Unordered, so one room that hangs takes one slot. `buffered` would
        // hold every finished room behind it, and those keep their slots.
        .buffer_unordered(MARK_READ_CONCURRENCY)
        .collect()
        .await;
    results.sort_unstable_by_key(|(index, _)| *index);
    let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
    let failed = results.iter().filter(|room| room.error.is_some()).count();
    tracing::info!(
        rooms = results.len(),
        failed,
        elapsed_ms = started_at.elapsed().as_millis() as u64,
        "ephemeral: rooms marked read"
    );
    results
}

fn not_started() -> SendError {
    SendError::Timeout("the homeserver was too slow to reach this room".to_owned())
}

/// Log one room's outcome and turn it into its wire result.
fn mark_read_result(
    account_id: Uuid,
    room_id: String,
    sent: Result<String, SendError>,
) -> MarkRoomReadResultDto {
    let (event_id, error) = match sent {
        Ok(event_id) => {
            tracing::debug!(%account_id, %room_id, %event_id, "ephemeral: room marked read");
            (Some(event_id), None)
        }
        Err(err) => {
            tracing::warn!(%account_id, %room_id, error = ?err, "ephemeral: marking a room read failed");
            (None, Some(ApiError::from(err).into_body()))
        }
    };
    MarkRoomReadResultDto {
        account_id,
        room_id,
        event_id,
        error,
    }
}

/// Set the typing indicator
///
/// Set (or clear) this account's typing indicator in a room.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/typing",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = TypingRequest,
    responses(
        (status = 200, description = "Typing notice sent", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Operation not permitted", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); a write may still take effect", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
    ),
    tag = "ephemeral",
)]
pub async fn send_typing_notice(
    State(ephemeral): State<Arc<dyn EphemeralSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(req): Json<TypingRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let started_at = Instant::now();
    match ephemeral
        .send_typing_notice(account_id, &room_id, req.typing)
        .await
    {
        Ok(()) => {
            tracing::debug!(
                account_id = %account_id,
                room_id = %room_id,
                typing = req.typing,
                elapsed_ms = started_at.elapsed().as_millis(),
                "ephemeral: typing notice sent"
            );
            Ok(ApiResponse::new(serde_json::json!({})))
        }
        Err(err) => {
            // Only `debug`: unlike a read receipt, a dropped typing notice
            // leaves no durable wrong state behind — it expires on its own.
            tracing::debug!(
                account_id = %account_id,
                room_id = %room_id,
                typing = req.typing,
                elapsed_ms = started_at.elapsed().as_millis(),
                error = ?err,
                "ephemeral: typing notice failed"
            );
            Err(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;

    /// Answers a room by its name: `hang` never does, `refuse` fails, and any
    /// other is read after a second, or after nine for `slow`. Counts how many
    /// are in flight.
    #[derive(Default)]
    struct FakeRooms {
        running: AtomicUsize,
        most_running: AtomicUsize,
        started: AtomicUsize,
        finished: AtomicUsize,
        /// The time each room was given, in the order they started.
        time_left: Mutex<Vec<Duration>>,
        /// The span each room ran in.
        spans: Mutex<Vec<Option<&'static str>>>,
    }

    #[async_trait::async_trait]
    impl EphemeralSender for FakeRooms {
        async fn send_read_receipt(&self, _: Uuid, _: &str, _: &str) -> Result<(), SendError> {
            unreachable!("marking rooms read names no event")
        }

        async fn send_typing_notice(&self, _: Uuid, _: &str, _: bool) -> Result<(), SendError> {
            unreachable!("marking rooms read sends no typing notice")
        }

        async fn mark_room_read(
            &self,
            _: Uuid,
            room_id: &str,
            time_left: Duration,
        ) -> Result<String, SendError> {
            self.started.fetch_add(1, Ordering::SeqCst);
            self.time_left.lock().unwrap().push(time_left);
            let span = tracing::Span::current().metadata().map(|span| span.name());
            self.spans.lock().unwrap().push(span);
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_running.fetch_max(running, Ordering::SeqCst);
            let answers_after = if room_id.starts_with("!hang") {
                Duration::MAX
            } else if room_id.starts_with("!slow") {
                Duration::from_secs(9)
            } else {
                Duration::from_secs(1)
            };
            tokio::time::sleep(answers_after.min(time_left)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            self.finished.fetch_add(1, Ordering::SeqCst);
            if answers_after > time_left {
                return Err(SendError::Timeout("hung".to_owned()));
            }
            if room_id.starts_with("!refuse") {
                return Err(SendError::Upstream("no".to_owned()));
            }
            Ok(format!("$newest-{room_id}"))
        }
    }

    async fn mark(fake: &Arc<FakeRooms>, names: &[String]) -> Vec<MarkRoomReadResultDto> {
        let rooms = names.iter().map(|name| (Uuid::nil(), name.clone()));
        mark_each_read(fake.clone(), rooms.collect()).await
    }

    fn code(result: &MarkRoomReadResultDto) -> Option<&str> {
        result.error.as_ref().map(|error| error.code.as_str())
    }

    #[tokio::test(start_paused = true)]
    async fn one_hung_and_one_refused_room_leave_the_rest_marked_in_order() {
        let fake = Arc::new(FakeRooms::default());
        let mut names: Vec<String> = (0..40).map(|n| format!("!room-{n}")).collect();
        names[0] = "!hang".to_owned();
        names[5] = "!refuse".to_owned();

        let results = mark(&fake, &names).await;

        let answered: Vec<_> = results.iter().map(|room| room.room_id.clone()).collect();
        assert_eq!(answered, names, "in request order");
        for (index, result) in results.iter().enumerate() {
            let expected = match index {
                0 => Some("gateway_timeout"),
                5 => Some("bad_gateway"),
                _ => None,
            };
            assert_eq!(code(result), expected, "{}", result.room_id);
            assert_eq!(result.event_id.is_some(), expected.is_none());
        }
        assert_eq!(
            fake.most_running.load(Ordering::SeqCst),
            MARK_READ_CONCURRENCY
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_homeserver_that_stops_answering_costs_one_deadline_in_all() {
        let fake = Arc::new(FakeRooms::default());
        let names: Vec<String> = (0..100).map(|n| format!("!hang-{n}")).collect();
        let before = tokio::time::Instant::now();

        let results = mark(&fake, &names).await;

        assert_eq!(before.elapsed().as_secs(), MARK_READ_DEADLINE.as_secs());
        assert_eq!(results.len(), 100);
        assert!(results
            .iter()
            .all(|room| code(room) == Some("gateway_timeout")));
        // The rooms still waiting at the deadline send nothing.
        assert_eq!(fake.started.load(Ordering::SeqCst), MARK_READ_CONCURRENCY);
    }

    /// Each room is told what is left of the deadline, for the gateway to time
    /// it out and report that, and is not started with too little to go on.
    #[tokio::test(start_paused = true)]
    async fn a_room_is_given_the_time_left_or_not_started() {
        let fake = Arc::new(FakeRooms::default());
        let names: Vec<String> = (0..32).map(|n| format!("!slow-{n}")).collect();

        let results = mark(&fake, &names).await;

        let given: Vec<_> = fake.time_left.lock().unwrap().clone();
        let secs: Vec<_> = given
            .iter()
            // The timer rounds each wait up to a millisecond.
            .map(|time| time.as_secs_f64().round() as u64)
            .collect();
        let eight = |secs: u64| std::iter::repeat_n(secs, 8);
        let expected: Vec<_> = eight(30).chain(eight(21)).chain(eight(12)).collect();
        assert_eq!(secs, expected, "the last eight had three seconds");
        for (index, result) in results.iter().enumerate() {
            let expected = (index >= given.len()).then_some("gateway_timeout");
            assert_eq!(code(result), expected, "{}", result.room_id);
        }
    }

    fn request(names: &[&str]) -> Json<MarkRoomsReadRequest> {
        let rooms: Vec<_> = names
            .iter()
            .map(|name| serde_json::json!({ "account_id": Uuid::nil(), "room_id": name }))
            .collect();
        Json(serde_json::from_value(serde_json::json!({ "rooms": rooms })).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_goes_away_does_not_stop_the_rooms() {
        let fake = Arc::new(FakeRooms::default());
        let request = mark_rooms_read(State(fake.clone()), request(&["!a", "!b", "!slow"]));

        let dropped = tokio::time::timeout(Duration::from_millis(100), request).await;

        assert!(dropped.is_err(), "the request was still running");
        assert_eq!(fake.finished.load(Ordering::SeqCst), 0);
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(fake.finished.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn the_rooms_are_marked_in_the_span_of_the_request() {
        let _subscriber = tracing::subscriber::set_default(tracing_subscriber::fmt().finish());
        // A second, inert dispatcher keeps a parallel test's callsite interest
        // from being cached against its thread's lack of a subscriber.
        let _inert = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        tokio::time::pause();
        let fake = Arc::new(FakeRooms::default());

        let answer = mark_rooms_read(State(fake.clone()), request(&["!a", "!b"]))
            .instrument(tracing::info_span!("request"))
            .await;

        assert!(answer.is_ok());
        assert_eq!(*fake.spans.lock().unwrap(), [Some("request"); 2]);
    }
}
