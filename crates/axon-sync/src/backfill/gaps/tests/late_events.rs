//! Events that reach the homeserver long after they were sent (#1150): sync
//! delivers them as new, and `/messages` lists them deep in the room's history.
//! The stand-in homeserver answers as Synapse 1.167 does.

use matrix_sdk_base::sync::LeftRoomUpdate;

use super::*;

impl Upstream {
    /// Where a room's event `i` sits in room history.
    pub(super) fn depth(&self, events: &[Value], i: usize) -> i64 {
        let id = events[i]["event_id"].as_str().unwrap();
        self.depths.get(id).copied().unwrap_or((i as i64 + 1) * 100)
    }
}

/// `s{stream}_0` or `t{depth}-{stream}_0`, as `(depth, stream)`. Event `i` has
/// stream position `i + 1`, so `s{i}_0` sits just before it.
fn parse(token: &str) -> (Option<i64>, i64) {
    let key = token.strip_suffix("_0").expect("a Synapse token");
    match key.strip_prefix('t') {
        Some(history) => {
            let (depth, stream) = history.split_once('-').unwrap();
            (Some(depth.parse().unwrap()), stream.parse().unwrap())
        }
        None => (None, key.strip_prefix('s').unwrap().parse().unwrap()),
    }
}

/// One backward `/messages` page. The events are in room order, but `to`, and a
/// live `from`, select them by stream position. A `from` whose stream part is
/// not above that of `to` gets an empty page and no `end`, whatever is left.
pub(super) fn synapse_page(
    upstream: &Upstream,
    events: &[Value],
    from: Option<&str>,
    to: Option<&str>,
    limit: usize,
) -> Value {
    let mut rows: Vec<(i64, i64, usize)> = (0..events.len())
        .map(|i| (upstream.depth(events, i), i as i64 + 1, i))
        .collect();
    rows.sort_unstable();
    rows.reverse();
    let (depth, stream) = from.map_or((None, events.len() as i64), parse);
    let to = to.map(|to| parse(to).1);
    if to.is_some_and(|to| stream <= to) {
        return json!({"chunk": [], "start": "start"});
    }
    rows.retain(|row| {
        depth.map_or(row.1 <= stream, |depth| (row.0, row.1) <= (depth, stream))
            && to.is_none_or(|to| row.1 > to)
    });
    rows.truncate(limit);
    let chunk: Vec<&Value> = rows
        .iter()
        .map(|row| &events[row.2])
        .filter(|event| {
            !upstream
                .hidden
                .contains(event["event_id"].as_str().unwrap())
        })
        .collect();
    let mut body = json!({"chunk": chunk, "start": "start"});
    if let Some((depth, stream, _)) = rows.last() {
        body["end"] = json!(format!("t{depth}-{}_0", stream - 1));
    }
    body
}

impl Harness {
    /// Place events at the bottom of the room's history, whenever they arrive.
    fn arrive_late(&self, tag: &str, late: std::ops::Range<usize>) {
        let mut up = self.upstream.lock().unwrap();
        for i in late {
            up.depths.insert(Self::event_id(tag, i), 1 + i as i64);
        }
    }

    /// A room with ten stored events, whose marker sits before event 5.
    async fn with_marker(tag: &'static str, inline: bool) -> (Self, GapWatcher) {
        let mut h = Self::build(&[tag], inline).await;
        h.upstream.lock().unwrap().synapse = true;
        let mut watcher = h.watcher().await;
        h.append(tag, 10);
        for response in [deliver(tag, 0, 5), deliver(tag, 5, 10)] {
            let updates = h.sync(&[response]).await;
            watcher.observe(&updates).await;
        }
        (h, watcher)
    }

    async fn saved_marker(&self, tag: &str) -> Option<String> {
        sqlx_core::query_scalar::query_scalar(
            "SELECT token FROM room_sync_markers WHERE account_id = $1 AND room_id = $2",
        )
        .bind(self.account_id)
        .bind(self.room(tag))
        .fetch_optional(self.store.pool())
        .await
        .unwrap()
    }

    async fn end_backoff(&self) {
        sqlx_core::query::query(
            "UPDATE room_timeline_gaps SET retry_at = NULL WHERE account_id = $1",
        )
        .bind(self.account_id)
        .execute(self.store.pool())
        .await
        .unwrap();
    }

    /// Every event of a hole ranks below the batch after it, and no lower than
    /// the last event stored before it, wherever room history lists it.
    async fn assert_hole_ranks_in_place(
        &self,
        tag: &str,
        hole: std::ops::Range<usize>,
        batch: std::ops::Range<usize>,
    ) {
        let arrivals = self.arrivals(tag).await;
        assert!(ranks_below(&arrivals, hole.clone(), batch), "{arrivals:?}");
        let before = arrivals[&(hole.start - 1)];
        assert!(hole.clone().all(|i| arrivals[&i] >= before), "{arrivals:?}");
    }
}

fn marker(position: usize) -> Option<String> {
    Some(format!("s{position}_0"))
}

/// The hole holds events that room history lists below everything stored. They
/// are fetched whatever the hole's length, which moves the page boundaries: one
/// length ends a page on the first event after the marker, where Synapse
/// reports the walk finished with the late events still to come. That holds
/// too when the page leaves that event out.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn late_events_in_a_hole_are_fetched_wherever_its_pages_end() {
    for hidden in [false, true] {
        for on_time in 1..=PAGE as usize {
            let case = format!("on_time={on_time} hidden={hidden}");
            let (mut h, mut watcher) = Harness::with_marker("a", false).await;
            if hidden {
                let first = Harness::event_id("a", 5);
                h.upstream.lock().unwrap().hidden.insert(first);
            }
            let batch = 16 + on_time;
            h.append("a", 6 + on_time + 5);
            h.arrive_late("a", 10..16);
            let limited = h.sync(&[deliver("a", batch, batch + 5).limited()]).await;
            watcher.observe(&limited).await;
            assert_eq!(h.gaps().await[0].to_token, marker(5), "{case}");

            h.fill().await;
            assert!(h.gaps().await.is_empty(), "{case}");
            assert_eq!(h.stored("a").await, range(0, batch + 5), "{case}");
            h.assert_hole_ranks_in_place("a", 10..batch, batch..batch + 5)
                .await;
            h.finish().await;
        }
    }
}

/// A new sync connection's first response points into room history, below late
/// events that arrived meanwhile. The walk starts at the live end instead.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_history_token_is_not_where_a_bounded_walk_starts() {
    let (mut h, mut watcher) = Harness::with_marker("a", false).await;
    h.append("a", 12);
    h.arrive_late("a", 10..17);
    let mut newest = deliver("a", 17, 22).limited();
    newest.history = true;
    let limited = h.sync(&[newest]).await;
    watcher.observe(&limited).await;
    let row = h.gaps().await.pop().expect("recorded");
    assert_eq!((row.from_token, row.to_token), (None, marker(5)));

    h.fill().await;
    assert!(h.gaps().await.is_empty());
    assert_eq!(h.stored("a").await, range(0, 22));
    h.assert_hole_ranks_in_place("a", 10..17, 17..22).await;

    // The response did not move the marker, so the next hole reaches as far.
    h.append("a", 10);
    let limited = h.sync(&[deliver("a", 27, 32).limited()]).await;
    watcher.observe(&limited).await;
    assert_eq!(h.gaps().await[0].to_token, marker(5));
    h.finish().await;
}

/// A restart reads the saved marker. While a hole has no row yet, later
/// markers stay unsaved: the hole would otherwise start from one of them, and
/// skip everything it is there to fill.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_marker_is_not_saved_past_a_hole_without_a_row() {
    let (mut h, _) = Harness::with_marker("a", true).await;
    let recorder = Arc::clone(h.recorder.as_ref().unwrap());
    let joined = h.joined_rooms();
    recorder.drain(&joined).await;
    recorder.save_markers().await;
    assert_eq!(h.saved_marker("a").await, marker(5));

    let failures = InjectedFailures::install(
        &h.store,
        "room_timeline_gaps",
        &format!("NEW.room_id = '{}'", h.room("a")),
        1_000,
    )
    .await;
    h.append("a", 15);
    h.arrive_late("a", 10..15);
    h.sync(&[deliver("a", 20, 25).limited()]).await;
    h.append("a", 1);
    h.sync(&[deliver("a", 25, 26)]).await;
    recorder.save_markers().await;
    assert_eq!(h.saved_marker("a").await, marker(5), "held back");

    failures.remove().await;
    tokio::time::sleep(PENDING_RETRY + Duration::from_millis(100)).await;
    recorder.drain(&joined).await;
    assert_eq!(h.gaps().await[0].to_token, marker(5));
    recorder.save_markers().await;
    assert_eq!(h.saved_marker("a").await, marker(25));
    h.fill().await;
    assert_eq!(h.stored("a").await, range(0, 26));

    // A new run has only the saved marker.
    let mut restarted = h.watcher().await;
    h.append("a", 10);
    let limited = h.sync(&[deliver("a", 31, 36).limited()]).await;
    restarted.observe(&limited).await;
    assert!(h.gaps().await.iter().any(|row| row.to_token == marker(25)));
    h.finish().await;
}

/// A marker the database refuses is kept for the next save, unless a newer one
/// replaced it.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_refused_marker_is_saved_later() {
    let (h, _) = Harness::with_marker("a", true).await;
    let recorder = Arc::clone(h.recorder.as_ref().unwrap());
    recorder.drain(&h.joined_rooms()).await;
    let failures = InjectedFailures::install(
        &h.store,
        "room_sync_markers",
        &format!("NEW.room_id = '{}'", h.room("a")),
        1,
    )
    .await;
    recorder.save_markers().await;
    assert_eq!(h.saved_marker("a").await, None);
    recorder.save_markers().await;
    assert_eq!(h.saved_marker("a").await, marker(5));
    failures.remove().await;
    h.finish().await;
}

/// A lag probe reads back to the room's marker from before the lag, saved or
/// not, even when the probe is refused and a later response moves the marker
/// before the retry.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_lag_probe_fetches_late_events() {
    for saved in [false, true] {
        for refused in [false, true] {
            let case = format!("saved={saved} refused={refused}");
            let (mut h, mut watcher) = Harness::with_marker("a", false).await;
            if saved {
                let markers = watcher.unsaved_markers();
                h.store
                    .save_sync_markers(h.account_id, &markers)
                    .await
                    .unwrap();
                watcher.markers_saved(&markers);
            }
            h.append("a", 20);
            h.arrive_late("a", 10..16);
            h.sync(&[deliver("a", 25, 30).limited()]).await;
            h.append("a", 1);
            let next = h.sync(&[deliver("a", 30, 31)]).await;
            let failures = InjectedFailures::install(
                &h.store,
                "room_timeline_gaps",
                &format!("NEW.room_id = '{}'", h.room("a")),
                u32::from(refused),
            )
            .await;
            watcher.lagged(1, &h.joined_rooms()).await;
            watcher.observe(&next).await;
            assert_eq!(watcher.markers[h.room("a")], marker(30));
            if refused {
                assert!(h.gaps().await.is_empty(), "{case}");
                // A second lag meanwhile keeps the first one's marker.
                watcher.lagged(1, &h.joined_rooms()).await;
                tokio::time::sleep(PENDING_RETRY * 2 + Duration::from_millis(100)).await;
                watcher.retry_pending(&h.joined_rooms()).await;
            }
            failures.remove().await;
            assert_eq!(h.gaps().await[0].to_token, marker(5), "{case}");

            h.fill().await;
            assert!(h.gaps().await.is_empty(), "{case}");
            assert_eq!(h.stored("a").await, range(0, 31), "{case}");
            h.assert_hole_ranks_in_place("a", 10..25, 25..31).await;
            h.finish().await;
        }
    }
}

/// A stop saves what the interval has not yet. A room left just before it must
/// not find its old marker after a restart.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn stopping_saves_the_markers() {
    let (h, _) = Harness::with_marker("a", true).await;
    let recorder = Arc::clone(h.recorder.as_ref().unwrap());
    recorder.drain(&h.joined_rooms()).await;
    let stopped = CancellationToken::new();
    stopped.cancel();
    watch(Arc::clone(&recorder), h.client.clone(), stopped.clone()).await;
    assert_eq!(h.saved_marker("a").await, marker(5));

    let mut left = RoomUpdates::default();
    left.left
        .insert(h.room("a").parse().unwrap(), LeftRoomUpdate::default());
    recorder.state.lock().await.1.observe(&left).await;
    watch(recorder, h.client.clone(), stopped).await;
    assert_eq!(h.saved_marker("a").await, None);
    h.finish().await;
}

/// Synapse can spend minutes fetching over federation before it answers a page
/// the marker cuts short. After two timeouts the row falls back to stopping at
/// stored history, so the ordinary part of the hole is still filled.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn repeated_timeouts_give_up_the_marker() {
    let (mut h, mut watcher) = Harness::with_marker("a", false).await;
    h.append("a", 20);
    h.arrive_late("a", 10..16);
    let limited = h.sync(&[deliver("a", 25, 30).limited()]).await;
    watcher.observe(&limited).await;

    let mut params = h.params(false);
    params.page_timeout = Duration::from_millis(100);
    h.upstream.lock().unwrap().hang = true;
    for expected in [marker(5), None] {
        // A fresh gate: a timeout holds its slot for minutes.
        Filler {
            client: &h.client,
            ctx: &h.ctx,
            params: &params,
            health: &h.health,
            gate: &HomeserverGate::for_test(),
            cancel: &h.cancel,
        }
        .fill()
        .await;
        let row = h.gaps().await.pop().expect("kept");
        assert_eq!(row.to_token, expected);
        assert_eq!(row.from_token, marker(25), "the walk goes on");
        h.end_backoff().await;
    }

    h.upstream.lock().unwrap().hang = false;
    h.fill().await;
    assert!(h.gaps().await.is_empty());
    assert_eq!(h.stored("a").await, &range(0, 10) | &range(16, 30));
    h.finish().await;
}

/// A rejection can be about either token, so the restarted row carries neither.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_rejected_marker_restarts_the_row_without_it() {
    let (mut h, mut watcher) = Harness::with_marker("a", false).await;
    h.append("a", 20);
    let limited = h.sync(&[deliver("a", 25, 30).limited()]).await;
    watcher.observe(&limited).await;
    h.upstream
        .lock()
        .unwrap()
        .rejected
        .insert(marker(5).unwrap());

    h.fill().await;
    let row = h.gaps().await.pop().expect("kept");
    assert_eq!(row.origin, GapOrigin::TokenRejected);
    assert_eq!((row.from_token, row.to_token), (None, None));
    h.fill().await;
    assert!(h.gaps().await.is_empty());
    assert_eq!(h.stored("a").await, range(0, 30));
    h.finish().await;
}

/// A room's marker goes when the account leaves, so that a rejoin does not page
/// everything said while it was away (#1149).
#[tokio::test]
#[ignore = "requires Postgres"]
async fn leaving_a_room_forgets_its_marker() {
    let (mut h, mut watcher) = Harness::with_marker("a", false).await;
    let markers = watcher.unsaved_markers();
    h.store
        .save_sync_markers(h.account_id, &markers)
        .await
        .unwrap();
    assert_eq!(h.saved_marker("a").await, marker(5));

    let mut left = RoomUpdates::default();
    left.left
        .insert(h.room("a").parse().unwrap(), LeftRoomUpdate::default());
    watcher.observe(&left).await;
    h.append("a", 20);
    let mut rejoined = deliver("a", 25, 30).limited();
    rejoined.history = true;
    let limited = h.sync(&[rejoined]).await;
    watcher.observe(&limited).await;
    let row = h.gaps().await.pop().expect("recorded");
    assert_eq!(row.to_token, None, "the saved marker is not used");
    assert!(row.from_token.is_some());

    // Nor does a lag probe use it.
    h.append("a", 1);
    h.sync(&[deliver("a", 30, 31)]).await;
    watcher.lagged(1, &h.joined_rooms()).await;
    assert_eq!(h.gaps().await[0].origin, GapOrigin::LagProbe);
    assert_eq!(h.gaps().await[0].to_token, None);

    let markers = watcher.unsaved_markers();
    h.store
        .save_sync_markers(h.account_id, &markers)
        .await
        .unwrap();
    assert_eq!(h.saved_marker("a").await, None);
    h.finish().await;
}

#[test]
fn a_page_ends_at_the_bound_by_stream_position_alone() {
    for (end, to, met) in [
        ("t200-419_1", "s419_7", true),
        ("t9-418_1", "s419_7", true),
        ("t9-420_1", "s419_7", false),
        // Backfilled over federation, so older than any marker.
        ("t9--5_1", "s419_7", true),
        ("unknown", "s419_7", false),
    ] {
        assert_eq!(ends_at_bound(end, to), met, "{end} {to}");
    }
}

/// Synapse serves both a bounded page and the same page one event shorter as
/// asked, whatever size is configured, so the two can differ.
#[test]
fn a_bounded_page_can_always_be_asked_for_one_event_shorter() {
    for (configured, used) in [
        (1, 2),
        (2, 2),
        (100, 100),
        (1000, 1000),
        (1001, 1000),
        (5000, 1000),
    ] {
        let size = bounded_page_size(configured);
        assert_eq!(size, used, "{configured}");
        let served = |limit: u32| limit.min(SYNAPSE_MAX_PAGE);
        assert!(served(size - 1) >= 1 && served(size - 1) < served(size));
    }
}
