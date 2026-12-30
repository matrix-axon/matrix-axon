//! History backfill engine (M10). See ADR 0043.
//!
//! A continuous, throttled, low-priority background task — one per account,
//! spawned alongside the re-decryption queue in
//! [`run_account`](crate::engine) — that pages each *joined* room's pre-existing
//! history backward through `/messages` and persists every event through the same
//! ingestion path as live sync
//! ([`persist_backfilled_event`]). So
//! hot columns, crypto siblings, redaction handling, the M8 aggregation indexes,
//! and the M9 search index all apply uniformly, and re-runs are idempotent
//! (`upsert_event` is `ON CONFLICT DO NOTHING`).
//!
//! Paging issues the `/messages` request directly rather than calling
//! [`Room::messages`](matrix_sdk::Room::messages), which additionally writes every
//! fetched event into the SDK's own event cache — a store axon never reads, since
//! Postgres holds the authoritative copy. Doing so duplicated all of history on
//! disk: on one live account, 390k orphaned rows / 1.8 GB of SQLite shadowing a
//! 728 MB `events` table. [`fetch_page`] replicates what `Room::messages` does
//! (send, then decrypt each event via the same [`matrix_sdk::Room::decrypt_event`]
//! the re-decryption queue uses) minus that cache write. See issue #287.
//!
//! A page's UTDs can miss a room key that lands between the decrypt attempt and
//! the row write, because the re-decryption queue drains that key before the row
//! exists. So each page watches the key-arrival stream from just before it is
//! decrypted, and once it is written re-checks only the sessions whose keys
//! arrived ([`KeyArrivalWatch`], #947).
//!
//! It is *not* a one-shot boot sweep: the task lives for the whole supervised run
//! and re-polls `joined_rooms()` when idle, so a newly joined or re-joined room is
//! picked up without a restart. Per-room progress is persisted after every page
//! (`room_backfill`), so backfill resumes where it left off across restarts.
//!
//! A room whose pages keep failing is backed off and eventually parked rather than
//! retried every sweep (ADR 0121): each failure is classified ([`PageFailure`]),
//! and the count, class and next-attempt time are persisted on the room's cursor
//! so they survive restarts. Only a homeserver rejection of the saved token sends
//! a room back to its live timeline end; a slow page is retried from the same
//! token. A homeserver can keep working on a `/messages` request long after axon
//! has given up on it, so every retry adds load the client cannot see.
//!
//! Every page also waits for a permit from the homeserver's load gate (ADR 0122),
//! shared with axon's other background callers, so a struggling homeserver
//! slows backfill down as a whole, not one room at a time.
//!
//! A timed-out page is its own failure class, because the gate holds a timed-out
//! request's slot for [`TIMEOUT_HOLD`]. The room waits at least that long before
//! its next page, longer for each timeout since its last fast page, and is paged
//! after the other rooms meanwhile. Otherwise a room that is merely expensive
//! (slow pages, with an occasional timeout) is the request waiting at the gate
//! every time its hold ends, and keeps the gate shut for every other caller
//! (ADR 0122's amendment of 2026-11-12, #1037).
//!
//! The same task fills the holes that limited syncs leave in stored history
//! ([`gaps`], ADR 0140), ahead of ordinary pages and whatever
//! `sync.backfill_enabled` says: with backfill off it pages only those. It
//! also runs the one-time pass that re-reads each room's stored history to
//! repair the holes left before they were recorded ([`verify`]), alternating
//! with ordinary pages.
//!
//! A disk-space safety valve ([`BackfillHealth`]) pauses paging when free space on
//! the guarded filesystem (`sync.backfill_disk_guard_path`, default the sync data
//! dir) is low — backfill grows storage unbounded ("to room start"), so it must
//! not fill the disk. Live sync is unaffected; only backfill pauses.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axon_core::SyncConfig;
use axon_store::{PageSpeed, RoomBackfillFailure, RoomBackfillState, StoreError};
use matrix_sdk::config::RequestConfig;
use matrix_sdk::deserialized_responses::TimelineEvent;
use matrix_sdk::ruma::api::client::message::get_message_events;
use matrix_sdk::ruma::events::{
    AnySyncMessageLikeEvent, AnySyncTimelineEvent, AnyTimelineEvent, SyncMessageLikeEvent,
};
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::Client;
use tokio_util::sync::CancellationToken;

use crate::engine::{persist_backfilled_event, EventWriteFailed, PersistContext};
use crate::homeserver_gate::{is_fast, GateError, HomeserverGate, Outcome, TIMEOUT_HOLD};
use crate::redecrypt::{
    paged_utd_session_id, recheck_backfilled_sessions, KeyArrivalWatch, RedecryptContext,
};

pub(crate) mod gaps;
mod verify;

/// The filesystem the disk-space valve guards: the configured override, else the
/// sync data dir. Shared by the valve (`disk_ok`) and the live `GET /v1/status`
/// free-space read ([`BackfillHealth::free_bytes`]).
pub(crate) fn guard_path(config: &SyncConfig) -> PathBuf {
    config
        .backfill_disk_guard_path
        .clone()
        .unwrap_or_else(|| config.data_dir.clone())
}

/// Delay before retrying a room after its first consecutive failure. Each further
/// failure doubles it, up to [`RETRY_MAX`] (ADR 0121).
const RETRY_BASE: Duration = Duration::from_secs(60);

/// Ceiling on the backoff between attempts on a failing room.
const RETRY_MAX: Duration = Duration::from_secs(60 * 60);

/// Consecutive failures after which a room is parked.
const PARK_AFTER: i32 = 5;

/// How long a parked room waits between attempts.
const PARK_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// The result of attempting to page one room once.
enum PageOutcome {
    /// Fetched and persisted at least one event — real backward progress.
    Paged,
    /// Nothing to do this sweep: the room is complete or at its depth cap.
    Idle,
    /// The homeserver did not serve the page; recorded against the room.
    Failed(PageFailure),
    /// Nothing to record against the room: cancellation, or a local store error
    /// after a page that the homeserver did serve. Retried next sweep.
    Abandoned,
}

/// Why the homeserver did not serve a backfill page — which decides what the
/// engine does next (ADR 0121).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageFailure {
    /// A `400` for a request that carried a resume token: the homeserver rejected
    /// the token. Clear it and page from the live end next sweep.
    Rejected,
    /// A `403` or `404`: the homeserver will not serve this room's history to the
    /// account. Park the room.
    Inaccessible,
    /// What the homeserver gate reads as a timeout: axon's page timeout, or the
    /// SDK's HTTP timeout. Retry the same token after at least the gate's
    /// [`TIMEOUT_HOLD`], growing with the room's timeout streak, then park.
    TimedOut,
    /// Anything else — a transport error, a `5xx`, a `429`. Retry the same token
    /// after a growing delay, then park.
    Retryable,
    /// The homeserver served the page, but the store failed while it was
    /// written or its progress saved: an event on it could not be written
    /// ([`EventWriteFailed`]), or a gap row's lookup or update failed. Moving
    /// past the page could lose an event for good, so the same token is
    /// retried after a growing delay, as for [`Retryable`](Self::Retryable),
    /// then parked. An event whose values the database rejects is skipped
    /// rather than counted here, so it cannot hold a cursor for good.
    StoreWrite,
    /// A live write repair exhausted available history with targets still
    /// missing. Park it and retry from the live end.
    MissingLiveEvents,
}

impl PageFailure {
    /// The `room_backfill.last_failure` value.
    fn as_str(self) -> &'static str {
        match self {
            PageFailure::Rejected => "rejected",
            PageFailure::Inaccessible => "inaccessible",
            PageFailure::TimedOut => "timed_out",
            PageFailure::Retryable => "retryable",
            PageFailure::StoreWrite => "store_write",
            PageFailure::MissingLiveEvents => "missing_live_events",
        }
    }

    /// Classify a failed `/messages` call. `had_token` is whether the request
    /// carried a `from` token: a `400` without one says nothing about a token.
    /// A timeout is decided by the gate's own rule, so the two cannot disagree.
    pub(crate) fn of(err: &matrix_sdk::Error, had_token: bool) -> Self {
        if err.outcome() == Outcome::TimedOut {
            return PageFailure::TimedOut;
        }
        Self::of_status(
            err.as_client_api_error().map(|e| e.status_code.as_u16()),
            had_token,
        )
    }

    /// The status-code rule behind [`of`](Self::of), split out so it can be
    /// tested without standing up an SDK error. `None` is a failure with no
    /// homeserver response (transport error, timeout).
    fn of_status(status: Option<u16>, had_token: bool) -> Self {
        match status {
            Some(400) if had_token => PageFailure::Rejected,
            Some(403 | 404) => PageFailure::Inaccessible,
            _ => PageFailure::Retryable,
        }
    }
}

/// The backoff before the `failures`th consecutive failure's retry: `RETRY_BASE`
/// doubled `failures - 1` times, capped at `RETRY_MAX`.
fn retry_delay(failures: i32) -> Duration {
    backoff(RETRY_BASE, failures)
}

/// The backoff before retrying a room after its `streak`th timeout since its last
/// fast page: [`TIMEOUT_HOLD`] doubled `streak - 1` times, capped at
/// [`RETRY_MAX`]. Never shorter than the hold, so the room is not the request
/// waiting at the gate when the slot its timeout left behind is released.
fn timeout_retry_delay(streak: i32) -> Duration {
    backoff(TIMEOUT_HOLD, streak)
}

/// `base` doubled `n - 1` times, capped at [`RETRY_MAX`]. An `n` below 1 gives
/// `base`, and the doublings stop at 16 so the multiplier cannot overflow.
fn backoff(base: Duration, n: i32) -> Duration {
    let doublings = n.saturating_sub(1).clamp(0, 16) as u32;
    base.saturating_mul(1 << doublings).min(RETRY_MAX)
}

/// What a failure does to a room that had already failed `prior` times in a row,
/// had its token rejected `prior_rejections` times in all, and had timed out
/// `prior_timeouts` times since its last fast page — its delay, whether it is
/// now parked, and whether its token is dropped.
///
/// A first rejection restarts the room from its live end at once. A later one
/// parks it as well: the pages back down to the same depth succeed and reset
/// `prior`, so a homeserver that rejects the token at that depth every time would
/// otherwise be walked back to it again and again with no delay.
pub(crate) fn failure_record(
    failure: PageFailure,
    prior: i32,
    prior_rejections: i32,
    prior_timeouts: i32,
) -> RoomBackfillFailure<'static> {
    let failures = prior.saturating_add(1);
    let (retry_after, parked, clear_token) = match failure {
        PageFailure::Rejected if prior_rejections > 0 => (PARK_FOR, true, true),
        PageFailure::Rejected => (Duration::ZERO, false, true),
        PageFailure::Inaccessible => (PARK_FOR, true, false),
        PageFailure::MissingLiveEvents => (PARK_FOR, true, true),
        PageFailure::TimedOut | PageFailure::Retryable | PageFailure::StoreWrite
            if failures >= PARK_AFTER =>
        {
            (PARK_FOR, true, false)
        }
        PageFailure::TimedOut => (
            timeout_retry_delay(prior_timeouts.saturating_add(1)),
            false,
            false,
        ),
        PageFailure::Retryable | PageFailure::StoreWrite => (retry_delay(failures), false, false),
    };
    RoomBackfillFailure {
        kind: failure.as_str(),
        retry_after,
        parked,
        clear_token,
        timed_out: failure == PageFailure::TimedOut,
    }
}

/// Persist a failed page against the room and log it. The transition into the
/// parked state is logged once at WARN; a parked room failing its daily retry
/// logs at INFO.
async fn record_failure(
    ctx: &PersistContext,
    room_id: &str,
    state: Option<&RoomBackfillState>,
    failure: PageFailure,
) {
    let account_id = ctx.account_id;
    let prior = state.map_or(0, |s| s.consecutive_failures);
    let prior_rejections = state.map_or(0, |s| s.token_rejections);
    let prior_timeouts = state.map_or(0, |s| s.timeout_streak);
    let was_parked = state.is_some_and(|s| s.parked);
    let record = failure_record(failure, prior, prior_rejections, prior_timeouts);
    let failures = prior.saturating_add(1);
    let retry_in_secs = record.retry_after.as_secs();
    if record.parked && !was_parked {
        tracing::warn!(
            account_id = %account_id,
            room_id = %room_id,
            failure = record.kind,
            failures,
            retry_in_secs,
            "backfill: parking room after repeated failures"
        );
    } else if record.parked {
        tracing::info!(
            account_id = %account_id,
            room_id = %room_id,
            failure = record.kind,
            failures,
            retry_in_secs,
            "backfill: parked room failed again"
        );
    } else if record.clear_token {
        tracing::warn!(
            account_id = %account_id,
            room_id = %room_id,
            "backfill: homeserver rejected the resume token; restarting from the live end"
        );
    } else {
        tracing::info!(
            account_id = %account_id,
            room_id = %room_id,
            failure = record.kind,
            failures,
            retry_in_secs,
            "backfill: backing off room"
        );
    }
    if let Err(err) = ctx
        .store
        .record_room_backfill_failure(account_id, room_id, record)
        .await
    {
        tracing::warn!(account_id = %account_id, room_id = %room_id, error = %err, "backfill: record failure failed");
    }
}

/// Shared, cheaply-cloneable view of the backfill disk-space valve: whether it has
/// paused paging, and (computed live) how much free space is on the guarded
/// filesystem. Held by the engine and read by the API status surface; the paused
/// flag is written by the backfill task.
#[derive(Clone, Default)]
pub struct BackfillHealth {
    inner: Arc<BackfillHealthInner>,
}

#[derive(Default)]
struct BackfillHealthInner {
    paused_low_disk: AtomicBool,
    /// Events gap pages inserted since the process started (ADR 0140), across
    /// every account.
    gap_events_recovered: AtomicU64,
    /// The filesystem whose free space is reported at `GET /v1/status`. `None`
    /// (test/default handles) reports 0 free.
    guard_path: Option<PathBuf>,
}

impl BackfillHealth {
    /// A handle reporting free space on `guard_path` (the valve's guarded
    /// filesystem). `None` — used by tests and the no-backfill default — reports 0.
    pub fn new(guard_path: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(BackfillHealthInner {
                paused_low_disk: AtomicBool::new(false),
                gap_events_recovered: AtomicU64::new(0),
                guard_path,
            }),
        }
    }

    /// Whether backfill is currently paused because free disk space is low.
    pub fn paused_low_disk(&self) -> bool {
        self.inner.paused_low_disk.load(Ordering::Relaxed)
    }

    /// Free bytes on the guarded filesystem, read **live** so `GET /v1/status` is
    /// accurate even when no backfill sweep has run recently (idle, disabled, or an
    /// account with no rooms). `0` if the path is unset or can't be stat'd.
    pub fn free_bytes(&self) -> u64 {
        self.inner
            .guard_path
            .as_ref()
            .and_then(|p| fs4::statvfs(p).ok())
            .map(|s| s.available_space())
            .unwrap_or(0)
    }

    /// Events that gap pages inserted since the process started (ADR 0140).
    pub fn gap_events_recovered(&self) -> u64 {
        self.inner.gap_events_recovered.load(Ordering::Relaxed)
    }

    fn add_gap_events_recovered(&self, inserted: u64) {
        self.inner
            .gap_events_recovered
            .fetch_add(inserted, Ordering::Relaxed);
    }

    /// Set the paused flag, returning the previous value so the caller can detect
    /// (and log) a transition.
    fn set_paused(&self, paused: bool) -> bool {
        self.inner.paused_low_disk.swap(paused, Ordering::Relaxed)
    }
}

/// Runtime knobs for the backfill task, derived from [`SyncConfig`].
#[derive(Clone)]
pub(crate) struct BackfillParams {
    /// `sync.backfill_enabled`: walk `room_backfill`. Gap rows are paged
    /// either way (ADR 0140).
    enabled: bool,
    /// `sync.history_verify_enabled`: run the verification pass (ADR 0140
    /// decision 4), whatever `enabled` says.
    verify_enabled: bool,
    /// `sync.timeline_limit`, which sets how many of a room's first stored
    /// events its verification floor is read from.
    timeline_limit: u32,
    page_size: u32,
    /// Per-room event cap (0 = unbounded / "to room start").
    target_depth: u64,
    throttle: Duration,
    /// Per-request timeout for one `/messages` page.
    page_timeout: Duration,
    idle_poll: Duration,
    min_free_bytes: u64,
    min_free_percent: f64,
    /// Filesystem whose free space gates backfill (the sync data dir).
    guard_path: PathBuf,
}

impl BackfillParams {
    pub(crate) fn from_config(config: &SyncConfig) -> Self {
        Self {
            enabled: config.backfill_enabled,
            verify_enabled: config.history_verify_enabled,
            timeline_limit: config.timeline_limit,
            page_size: config.backfill_page_size.max(1),
            target_depth: config.backfill_target_depth,
            throttle: Duration::from_millis(config.backfill_throttle_ms),
            page_timeout: Duration::from_secs(config.backfill_page_timeout_secs.max(1)),
            idle_poll: Duration::from_secs(config.backfill_idle_poll_secs.max(1)),
            min_free_bytes: config.backfill_min_free_bytes,
            min_free_percent: config.backfill_min_free_percent,
            guard_path: guard_path(config),
        }
    }
}

/// Whether there is enough free disk to keep backfilling, recording the result
/// (and logging pause/resume transitions) on `health`. A stat failure is treated
/// as "ok" (don't wedge backfill on an unreadable path) but logged.
fn disk_ok(params: &BackfillParams, health: &BackfillHealth, account_id: uuid::Uuid) -> bool {
    let (paused, free) = match fs4::statvfs(&params.guard_path) {
        Ok(stats) => {
            let free = stats.available_space();
            let total = stats.total_space();
            let pct = if total > 0 {
                (free as f64 / total as f64) * 100.0
            } else {
                100.0
            };
            let low = free < params.min_free_bytes || pct < params.min_free_percent;
            (low, free)
        }
        Err(err) => {
            tracing::warn!(
                account_id = %account_id,
                path = %params.guard_path.display(),
                error = %err,
                "backfill disk-space check failed; proceeding"
            );
            // Don't wedge backfill on an unreadable path. `free` here is only for
            // the transition log below; the live `GET /v1/status` free-space read
            // is separate.
            (false, 0)
        }
    };
    let was_paused = health.set_paused(paused);
    if was_paused != paused {
        if paused {
            tracing::warn!(account_id = %account_id, free_bytes = free, "backfill paused: low disk space");
        } else {
            tracing::info!(account_id = %account_id, free_bytes = free, "backfill resuming: disk space recovered");
        }
    }
    !paused
}

/// Run the backfill task for one account until `cancel` fires.
///
/// The task first pages the account's open gap rows (ADR 0140), and keeps
/// them ahead of ordinary backfill: after each ordinary page, any hole
/// recorded meanwhile is paged before the next one. With `backfill_enabled`
/// off, the task never walks `room_backfill`.
///
/// The verification pass (ADR 0140 decision 4) gets one page after each
/// ordinary page, so neither starves the other, and every page for up to
/// `idle_poll` when a sweep had no ordinary page to fetch. Then the next
/// sweep picks up rooms joined meanwhile.
pub(crate) async fn run(
    client: Client,
    ctx: PersistContext,
    params: BackfillParams,
    health: BackfillHealth,
    gate: Arc<HomeserverGate>,
    gaps: Arc<gaps::GapSignal>,
    cancel: CancellationToken,
) {
    let account_id = ctx.account_id;
    tracing::debug!(
        account_id = %account_id,
        backfill_enabled = params.enabled,
        "history backfill task started"
    );
    let filler = gaps::Filler {
        client: &client,
        ctx: &ctx,
        params: &params,
        health: &health,
        gate: &gate,
        cancel: &cancel,
    };
    let mut verifier = verify::Verifier::new(&client, &ctx, &params, &health, &gate, &cancel);

    loop {
        if cancel.is_cancelled() {
            return;
        }

        // Holes first: they cover recent history that live sync should have
        // delivered (ADR 0140 decision 2).
        gaps.take();
        let mut gap_pass = filler.fill().await;
        let mut last_fill = tokio::time::Instant::now();
        if cancel.is_cancelled() {
            return;
        }
        let mut progressed = gap_pass.progressed;
        verifier.refresh().await;

        // Load every room's cursor once per sweep (one query) rather than a lookup
        // per room, so a large account doesn't hammer the DB each pass. With
        // backfill off there is no ordinary sweep, only gap rows and
        // verification.
        let cursors = if params.enabled {
            match ctx.store.list_room_backfill(account_id).await {
                Ok(c) => c,
                Err(err) => {
                    // Skip the sweep rather than run it with no cursors: every
                    // room would look new, page from its live end, and overwrite
                    // its saved deeper token with a shallower one (ADR 0121).
                    tracing::warn!(account_id = %account_id, error = %err, "backfill: list cursors failed; skipping this sweep");
                    idle(&params, &gaps, gap_pass, &cancel).await;
                    continue;
                }
            }
        } else {
            std::collections::HashMap::new()
        };
        let rooms = if params.enabled {
            sweep_order(client.joined_rooms(), &cursors)
        } else {
            Vec::new()
        };

        let mut ordinary_paged = false;
        for room in rooms {
            if cancel.is_cancelled() {
                return;
            }
            let room_id = room.room_id().as_str().to_owned();

            // Skip already-complete rooms without any per-room work — the common
            // steady state on an established account, and what keeps a mostly-done
            // account from re-touching every room each sweep.
            let state = cursors.get(&room_id);
            if state.is_some_and(|s| s.complete) {
                continue;
            }
            // A failing room waits out its backoff or park interval (ADR 0121)
            // without a request — the point is not to add load upstream.
            if state.is_some_and(|s| !s.retry_due) {
                continue;
            }
            // Disk guard checked per active room (covers the first too, so there is
            // no redundant pre-loop check): if low, abandon the sweep and fall
            // through to the idle wait below, which re-checks next round.
            if !disk_ok(&params, &health, account_id) {
                break;
            }

            match backfill_room_page(&ctx, &params, &gate, &room, state.cloned(), &cancel).await {
                PageOutcome::Paged => {
                    progressed = true;
                    ordinary_paged = true;
                    // Throttle *only* after real work, so completed/capped rooms
                    // don't add dead time that starves an actively-backfilling room
                    // on an account with many finished rooms.
                    if !throttle(&params, &cancel).await {
                        return;
                    }
                    // One verification page per ordinary page (ADR 0140
                    // decision 4).
                    match verifier.step().await {
                        verify::VerifyStep::Paged => {
                            if !throttle(&params, &cancel).await {
                                return;
                            }
                        }
                        verify::VerifyStep::Abandoned => return,
                        verify::VerifyStep::Failed | verify::VerifyStep::Idle => {}
                    }
                }
                PageOutcome::Idle | PageOutcome::Abandoned => {}
                PageOutcome::Failed(failure) => {
                    record_failure(&ctx, &room_id, state, failure).await;
                }
            }
            // A hole recorded during this sweep goes ahead of the next ordinary
            // page, rather than waiting for the sweep to end, which on a large
            // account can take hours. Rows still waiting (for their batch, or
            // a backoff) are re-checked here too, but not after every page.
            let recorded = gaps.take();
            if gaps_due(recorded, gap_pass, last_fill.elapsed()) {
                gap_pass = filler.fill().await;
                last_fill = tokio::time::Instant::now();
                progressed |= gap_pass.progressed;
            }
        }

        // Ordinary backfill had nothing to fetch (or is off): verification
        // takes the pages, for up to `idle_poll`, so a room joined meanwhile is
        // still picked up by the next sweep.
        if !ordinary_paged {
            let until = tokio::time::Instant::now() + params.idle_poll;
            loop {
                match verifier.step().await {
                    verify::VerifyStep::Paged => {
                        progressed = true;
                        if !throttle(&params, &cancel).await {
                            return;
                        }
                    }
                    verify::VerifyStep::Failed => {}
                    verify::VerifyStep::Idle => break,
                    verify::VerifyStep::Abandoned => return,
                }
                let recorded = gaps.take();
                if gaps_due(recorded, gap_pass, last_fill.elapsed()) {
                    gap_pass = filler.fill().await;
                    last_fill = tokio::time::Instant::now();
                    progressed |= gap_pass.progressed;
                }
                if cancel.is_cancelled() {
                    return;
                }
                if tokio::time::Instant::now() >= until {
                    break;
                }
            }
        }

        // Nothing advanced this pass (every room complete/capped, paused, or
        // failing): idle, then re-poll — this is how newly joined/re-joined rooms
        // are picked up without a restart, and it caps the cursor-read cadence for
        // a fully-backfilled account at one sweep per `idle_poll`.
        if !progressed {
            idle(&params, &gaps, gap_pass, &cancel).await;
        }
    }
}

/// Whether to page gap rows between two ordinary pages: at once when a hole
/// was recorded, and otherwise at most every [`gaps::AWAITING_RECHECK`] while a
/// row waits for its batch or a backoff. Re-checking after every page would
/// cost a row listing, and a batch check per waiting row, per ordinary page.
fn gaps_due(recorded: bool, pass: gaps::GapPass, since_last_fill: Duration) -> bool {
    recorded || (pass.pending() && since_last_fill >= gaps::AWAITING_RECHECK)
}

/// Sleep for the throttle between pages. `false` if cancelled meanwhile.
async fn throttle(params: &BackfillParams, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(params.throttle) => true,
    }
}

/// Wait for the next sweep: `idle_poll`, or less while a gap row awaits its
/// batch, and no longer than the watcher's next recorded hole.
async fn idle(
    params: &BackfillParams,
    gaps: &gaps::GapSignal,
    pass: gaps::GapPass,
    cancel: &CancellationToken,
) {
    let wait = if pass.awaiting_batch {
        params.idle_poll.min(gaps::AWAITING_RECHECK)
    } else {
        params.idle_poll
    };
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = gaps.recorded() => {}
        _ = tokio::time::sleep(wait) => {}
    }
}

/// The order to page rooms in one sweep: rooms whose pages have been timing out
/// go last, so the rooms that page normally are not stuck behind them. Stable,
/// so rooms keep their order otherwise.
fn sweep_order(
    mut rooms: Vec<matrix_sdk::Room>,
    cursors: &std::collections::HashMap<String, RoomBackfillState>,
) -> Vec<matrix_sdk::Room> {
    rooms.sort_by_key(|room| timing_out(cursors.get(room.room_id().as_str())));
    rooms
}

/// Whether a room has timed out since its last fast page.
fn timing_out(state: Option<&RoomBackfillState>) -> bool {
    state.is_some_and(|s| s.timeout_streak > 0)
}

/// Decrypt one paged event into the [`TimelineEvent`] the ingestion path expects.
///
/// Mirrors the SDK's own `Room::try_decrypt_event`, which `Room::messages` applies
/// to every fetched event, with two deliberate differences: no push context (axon
/// never reads `push_actions`, so computing them is pure waste — the re-decryption
/// queue passes `None` for the same reason), and no event-cache write.
///
/// An event whose keys haven't arrived yet comes back as a UTD `TimelineEvent`
/// rather than an error, exactly as on the live path; the re-decryption queue
/// back-fills it once keys arrive. A transient ledger failure instead tells
/// both pagers and linked reads to retry. Scope this check to one event so a
/// separately decrypted edit gets its own result.
pub(crate) async fn decrypt_paged_event(
    room: &matrix_sdk::Room,
    raw: Raw<AnyTimelineEvent>,
) -> Result<TimelineEvent, crate::megolm_replay::ReplayUnavailable> {
    if needs_decryption(&raw) {
        let decrypt = room.decrypt_event(raw.cast_ref_unchecked(), None);
        if let Ok(event) = crate::megolm_replay::track_failure(decrypt).await? {
            return Ok(event);
        }
    }
    Ok(TimelineEvent::from_plaintext(raw.cast()))
}

/// Whether a paged event is an original `m.room.encrypted` message-like event, and
/// so the one shape [`matrix_sdk::Room::decrypt_event`] accepts.
///
/// Split out from [`decrypt_paged_event`] because it is the classification the
/// bypass has to get right — everything else in the decrypt path is delegated to
/// the SDK. Anything else (plaintext, state, redacted) is passed through
/// undecrypted, matching the SDK's own `try_decrypt_event`.
fn needs_decryption(raw: &Raw<AnyTimelineEvent>) -> bool {
    matches!(
        raw.deserialize_as::<AnySyncTimelineEvent>(),
        Ok(AnySyncTimelineEvent::MessageLike(
            AnySyncMessageLikeEvent::RoomEncrypted(SyncMessageLikeEvent::Original(_))
        ))
    )
}

/// Why [`fetch_page`] returned no page.
enum FetchError {
    /// Local replay storage was unavailable. Retry the same page after backoff.
    ReplayUnavailable,
    /// The homeserver answered with an error, or the request failed in transit.
    Homeserver(matrix_sdk::Error),
    /// The request was still unanswered after the page timeout.
    TimedOut,
}

/// One fetched and decrypted `/messages` page.
struct Page {
    events: Vec<TimelineEvent>,
    /// The resume token for the next page; `None` once the room's history is
    /// exhausted.
    end: Option<String>,
    /// How fast the homeserver answered, by the gate's rule: under half the
    /// page timeout is fast, counted from when the request was sent, not from
    /// when it started waiting for a permit.
    speed: PageSpeed,
    /// The room keys that arrived from just before decryption on, read once
    /// the page is written (#947).
    key_arrivals: KeyArrivalWatch,
}

/// Fetch and decrypt one `/messages` page.
///
/// This is `Room::messages` minus its event-cache write — see the module docs and
/// issue #287. Everything else matches except retries: see [`send_page`].
///
/// `timeout` bounds the request only. Decryption is local work, so a slow decrypt
/// must not be recorded against the homeserver (ADR 0121); the caller's
/// cancellation still covers it. The same goes for the homeserver gate (ADR
/// 0122): the request waits for a permit first, the timeout starts once it has
/// one, and the permit is returned before decryption.
async fn fetch_page(
    gate: &Arc<HomeserverGate>,
    room: &matrix_sdk::Room,
    request: get_message_events::v3::Request,
    timeout: Duration,
) -> Result<Page, FetchError> {
    // The SDK's own timeout is the same length and also ends in a timed-out
    // failure, so it does not matter which fires first. The gate's outer one also
    // covers time the SDK spends before the request is on the wire.
    let client = room.client();
    let (response, elapsed) = send_gated(gate, &client, request, timeout).await?;

    // Subscribe before the first decrypt attempt, so a key that the attempt
    // misses is either buffered here or matched by the re-decryption queue
    // after the row is written. See `KeyArrivalWatch`.
    let key_arrivals = KeyArrivalWatch::start(&client).await;
    let mut events = Vec::with_capacity(response.chunk.len());
    for raw in response.chunk {
        let event = decrypt_paged_event(room, raw)
            .await
            .map_err(|_| FetchError::ReplayUnavailable)?;
        events.push(event);
    }

    // `state` is ignored: the paged timeline events are what backfill persists, and
    // room state arrives through live sync.
    Ok(Page {
        events,
        end: response.end,
        speed: if is_fast(elapsed, timeout) {
            PageSpeed::Fast
        } else {
            PageSpeed::Slow
        },
        key_arrivals,
    })
}

/// [`send_page`] under the homeserver gate, with how long the homeserver took.
async fn send_gated(
    gate: &Arc<HomeserverGate>,
    client: &Client,
    request: get_message_events::v3::Request,
    timeout: Duration,
) -> Result<(get_message_events::v3::Response, Duration), FetchError> {
    // The gate polls the request only once it has a permit, so the clock starts
    // when the request does.
    let timed = async {
        let started = tokio::time::Instant::now();
        send_page(client, request, timeout)
            .await
            .map(|response| (response, started.elapsed()))
    };
    match gate.call(timeout, timed).await {
        Ok(Ok(answered)) => Ok(answered),
        Ok(Err(err)) => Err(FetchError::Homeserver(err)),
        Err(_elapsed) => Err(FetchError::TimedOut),
    }
}

/// Send one `/messages` request with the SDK's internal retry disabled. The SDK
/// would otherwise retry a `5xx` or `429` with backoff inside the page timeout,
/// and each retry can start more federation work on the homeserver. The engine's
/// own backoff (ADR 0121) is the only retry. The SDK timeout is the configured
/// page timeout, so a raised `backfill_page_timeout_secs` is not cut short by the
/// SDK's 30 s default.
pub(crate) async fn send_page(
    client: &Client,
    request: get_message_events::v3::Request,
    timeout: Duration,
) -> Result<get_message_events::v3::Response, matrix_sdk::Error> {
    Ok(client
        .send(request)
        .with_request_config(RequestConfig::new().disable_retry().timeout(timeout))
        .await?)
}

/// Whether [`write_page`] wrote the whole page. `inserted` counts the rows the
/// page's own writes created, not events another writer stored meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    Complete {
        inserted: usize,
        /// Where the next page's events sit in arrival order, to save with its
        /// token (#1612).
        position: Option<i64>,
    },
    /// Cancelled part way. What was written stays, and is idempotent to write
    /// again.
    Abandoned,
    /// Every event was attempted, but `failed` could not be written
    /// ([`EventWriteFailed`]). The page must be fetched again: its token stays
    /// where it was.
    StoreFailed { failed: usize, inserted: usize },
}

/// Where a page began, which decides where its first events sit in arrival
/// order (#1612). A token comes with the position its walk saved, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageStart {
    /// The room's live end, so nothing stored is known to be newer.
    LiveEnd,
    /// A token saved by an earlier page.
    Token(Option<i64>),
    /// A token from this gap row: saved by an earlier page, or the one its
    /// limited sync returned, which starts before that sync's batch.
    Gap(i64, Option<i64>),
    /// The live end or a token of a gap row that is read back to its room's
    /// marker (#1150), with the position an earlier page saved.
    BoundedGap {
        gap_id: i64,
        live_end: bool,
        saved: Option<i64>,
    },
}

impl PageStart {
    fn of(had_token: bool, saved: Option<i64>) -> Self {
        if had_token {
            Self::Token(saved)
        } else {
            Self::LiveEnd
        }
    }

    /// The arrival position of the page's first event. `None` when nothing
    /// newer is known to be stored.
    ///
    /// Never read from the event's `origin_ts`: a clock that runs ahead would
    /// place the page above the messages it precedes.
    async fn position(
        self,
        ctx: &PersistContext,
        room_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let known = match self {
            Self::LiveEnd | Self::BoundedGap { live_end: true, .. } => return Ok(None),
            Self::BoundedGap { saved, .. } => saved,
            Self::Token(saved) => saved,
            Self::Gap(_, Some(saved)) => Some(saved),
            Self::Gap(gap_id, None) => ctx.store.position_before_gap_batch(gap_id).await?,
        };
        if known.is_some() {
            return Ok(known);
        }
        ctx.store
            .position_before_room(ctx.account_id, room_id)
            .await
    }

    /// The one position of every event a bounded gap page finds missing. They
    /// all arrived in the hole, including those listed below events stored
    /// before it, so passing a stored event does not lower it. `None` for any
    /// other page.
    async fn hole_position(self, ctx: &PersistContext) -> Result<Option<i64>, StoreError> {
        match self {
            Self::BoundedGap {
                saved: Some(saved), ..
            } => Ok(Some(saved)),
            Self::BoundedGap { gap_id, .. } => ctx.store.position_of_bounded_gap(gap_id).await,
            Self::LiveEnd | Self::Token(_) | Self::Gap(..) => Ok(None),
        }
    }
}

/// Persist one fetched page through the live ingestion path, then record its
/// UTD reasons and re-check the sessions whose keys arrived meanwhile. Shared
/// by ordinary backfill pages and gap pages (ADR 0140).
///
/// A backward page runs newest first, so each event is placed in arrival order
/// before every event already passed. Its row id would rank it above them: a
/// read receipt naming it then stops short of messages the user has read
/// (ADR 0089, #1612).
///
/// Events ahead of the first stored one are newer than everything stored: live
/// sync is about to deliver them. They are written oldest first and keep their
/// row ids, as live sync would have stored them.
async fn write_page(
    ctx: &PersistContext,
    room: &matrix_sdk::Room,
    events: &[TimelineEvent],
    start: PageStart,
    key_arrivals: KeyArrivalWatch,
    cancel: &CancellationToken,
) -> Written {
    let account_id = ctx.account_id;
    let event_ids = gaps::event_ids(events);
    let placed = async {
        let stored = ctx.store.positions_before(account_id, &event_ids).await?;
        let hole = start.hole_position(ctx).await?;
        let position = start.position(ctx, room.room_id().as_str()).await?;
        Ok::<_, StoreError>((stored, hole, position))
    };
    let (stored, hole, mut position) = match placed.await {
        Ok(placed) => placed,
        Err(err) => {
            tracing::warn!(%account_id, room_id = %room.room_id(), reason = err.diagnostic_reason(), "backfill: could not place the page in arrival order");
            return Written::StoreFailed {
                failed: events.len(),
                inserted: 0,
            };
        }
    };
    let is_stored = |event: &TimelineEvent| {
        event
            .event_id()
            .is_some_and(|id| stored.contains_key(id.as_str()))
    };
    let undelivered = if position.is_some() {
        0
    } else {
        events.iter().position(is_stored).unwrap_or(events.len())
    };
    let (undelivered, older) = events.split_at(undelivered);
    // UTD reasons for the page, written in one statement after it (ADR 0136
    // decision 2), including when the page is abandoned part way.
    let mut utd_reasons = Vec::new();
    let mut abandoned = false;
    // The megolm sessions of the page's UTDs, for the re-check below. Read
    // from the paged events, not the stored rows, so a UTD whose row already
    // existed (or failed to write) is still covered.
    let mut utd_sessions = BTreeSet::new();
    // Events that could not be written. The rest of the page is still written
    // (idempotently), and the caller fetches it again.
    let mut failed_writes = 0;
    let mut inserted = 0;
    // The events this page created at their own row ids.
    let mut unplaced = Vec::new();
    // The events this page stored that may change a poll's result.
    let mut poll_events = Vec::new();
    for (index, tev) in undelivered.iter().rev().chain(older).enumerate() {
        if cancel.is_cancelled() {
            abandoned = true;
            break;
        }
        if let Some(session_id) = paged_utd_session_id(tev) {
            utd_sessions.insert(session_id);
        }
        let passed = tev
            .event_id()
            .and_then(|id| stored.get(id.as_str()).copied());
        position = match (position, passed) {
            _ if hole.is_some() => hole.filter(|_| index >= undelivered.len()),
            (Some(position), Some(passed)) => Some(position.min(passed)),
            (position, passed) => position.or(passed),
        };
        match persist_backfilled_event(ctx, room, tev, position).await {
            Ok(persisted) => {
                inserted += usize::from(persisted.created);
                if persisted.created && position.is_none() {
                    unplaced.extend(tev.event_id().map(ToString::to_string));
                }
                if persisted.may_affect_poll {
                    poll_events.extend(tev.event_id().map(ToString::to_string));
                }
                utd_reasons.extend(persisted.utd);
            }
            Err(EventWriteFailed::EventRow | EventWriteFailed::ExistingUtd) => failed_writes += 1,
        }
    }
    // Live sync may have stored a newer event of the page meanwhile. Checked even
    // when the page is abandoned, because a retry finds these rows stored and
    // leaves them where they are.
    if !unplaced.is_empty() {
        match ctx
            .store
            .place_below_newer(account_id, &event_ids, &unplaced)
            .await
        {
            Ok(0) => {}
            Ok(moved) => {
                tracing::debug!(%account_id, room_id = %room.room_id(), moved, "backfill: live sync stored a newer event during the page; moved older ones below it");
            }
            Err(err) => {
                tracing::warn!(%account_id, room_id = %room.room_id(), reason = err.diagnostic_reason(), "backfill: could not check the page's arrival order; its events may rank above a newer live one");
            }
        }
    }
    if !utd_reasons.is_empty() {
        let batch: Vec<_> = utd_reasons
            .iter()
            .map(|(row, reason)| (row, reason.clone()))
            .collect();
        crate::redecrypt::record_utd_reasons(&ctx.store, account_id, &batch).await;
    }
    // Once per poll for the whole page, not once per vote, and also for a page
    // that was cut short, since a retry finds these rows already stored.
    crate::polls::publish_affected(&ctx.store, &ctx.live_tx, account_id, &poll_events).await;
    if abandoned {
        return Written::Abandoned;
    }
    // A key that landed while the page was being decrypted and written may
    // have been drained before its rows existed (#947). After the reasons
    // above, so a row that still fails keeps the re-check's newer reason.
    if !utd_sessions.is_empty() {
        let Some(client) = ctx.ingestion.upgrade(account_id, room) else {
            tracing::warn!(%account_id, room_id = %room.room_id(), "backfill client unavailable for key recheck");
            return Written::Abandoned;
        };
        recheck_backfilled_sessions(
            &client,
            room.room_id(),
            &RedecryptContext {
                store: &ctx.store,
                account_id,
                index: ctx.index.as_ref(),
                live_tx: &ctx.live_tx,
            },
            &utd_sessions,
            key_arrivals,
            cancel,
        )
        .await;
    }
    if failed_writes > 0 {
        return Written::StoreFailed {
            failed: failed_writes,
            inserted,
        };
    }
    let mut position = hole.or(position);
    // Every event kept its own row id, so the next page goes before the lowest.
    if position.is_none() {
        position = match ctx.store.positions_before(account_id, &event_ids).await {
            Ok(written) => written.into_values().min(),
            Err(err) => {
                tracing::warn!(%account_id, room_id = %room.room_id(), reason = err.diagnostic_reason(), "backfill: could not read where the page sits in arrival order");
                return Written::StoreFailed {
                    failed: events.len(),
                    inserted,
                };
            }
        };
    }
    Written::Complete { inserted, position }
}

/// Page one room one step older and persist the results, resuming from the saved
/// token (or the live timeline end when there is none — a first page, or after
/// the homeserver rejected the token).
async fn backfill_room_page(
    ctx: &PersistContext,
    params: &BackfillParams,
    gate: &Arc<HomeserverGate>,
    room: &matrix_sdk::Room,
    state: Option<RoomBackfillState>,
    cancel: &CancellationToken,
) -> PageOutcome {
    let account_id = ctx.account_id;
    let room_id = room.room_id().as_str().to_owned();

    let (from_token, saved, complete, count, failing) = match state {
        Some(s) => (
            s.oldest_seen_token,
            s.arrival_position,
            s.complete,
            s.events_backfilled,
            s.parked || s.consecutive_failures > 0,
        ),
        None => (None, None, false, 0, false),
    };
    if complete {
        return PageOutcome::Idle;
    }
    if params.target_depth != 0 && count as u64 >= params.target_depth {
        // A room can reach its cap with failures still recorded, when the cap is
        // lowered below a failing room's depth. It is not paged while the cap
        // stands, so no success would clear them, and status would count it as
        // parked.
        if failing {
            if let Err(err) = ctx
                .store
                .clear_room_backfill_failures(account_id, &room_id)
                .await
            {
                tracing::warn!(account_id = %account_id, room_id = %room_id, error = %err, "backfill: clear failures failed");
            }
        }
        return PageOutcome::Idle;
    }

    let mut request = get_message_events::v3::Request::backward(room.room_id().to_owned());
    request.limit = params.page_size.into();
    let had_token = from_token.is_some();
    request.from = from_token;

    // The `/messages` call crosses the homeserver boundary, so bound it: a timeout
    // on the request (inside `fetch_page`), and the cancellation token on the
    // request and the decryption after it. Without this, a hung request
    // would keep the backfill task parked inside the await, and shutdown / logout /
    // delete — which cancel the token and then await this task's handle — would
    // stall until the request eventually resolved.
    let Page {
        events,
        end,
        speed,
        key_arrivals,
    } = tokio::select! {
        biased;
        _ = cancel.cancelled() => return PageOutcome::Abandoned,
        result = fetch_page(gate, room, request, params.page_timeout) => match result {
            Ok(m) => m,
            Err(FetchError::ReplayUnavailable) => {
                return PageOutcome::Failed(PageFailure::StoreWrite);
            }
            Err(FetchError::Homeserver(err)) => {
                let failure = PageFailure::of(&err, had_token);
                tracing::warn!(account_id = %account_id, room_id = %room_id, error = %err, failure = failure.as_str(), "backfill: /messages page failed");
                return PageOutcome::Failed(failure);
            }
            Err(FetchError::TimedOut) => {
                // The homeserver may still be working on it: a timeout is never a
                // token rejection, so the same token is retried after a backoff.
                tracing::warn!(account_id = %account_id, room_id = %room_id, timeout_secs = params.page_timeout.as_secs(), "backfill: /messages page timed out");
                return PageOutcome::Failed(PageFailure::TimedOut);
            }
        },
    };

    let start = PageStart::of(had_token, saved);
    let position = match write_page(ctx, room, &events, start, key_arrivals, cancel).await {
        Written::Complete { position, .. } => position,
        Written::Abandoned => return PageOutcome::Abandoned,
        // Saving the cursor would move past events that are not stored.
        Written::StoreFailed { failed, .. } => {
            tracing::warn!(account_id = %account_id, room_id = %room_id, failed, "backfill: events on the page could not be stored; keeping the cursor to fetch it again");
            return PageOutcome::Failed(PageFailure::StoreWrite);
        }
    };

    let fetched = events.len();
    let complete = end.is_none();
    if let Err(err) = ctx
        .store
        .save_room_backfill(
            account_id,
            &room_id,
            end.as_deref().map(|token| (token, position)),
            complete,
            fetched as i64,
            speed,
        )
        .await
    {
        // The events landed but the cursor didn't advance; don't count this as
        // progress (the next sweep re-pages the same window — idempotent for
        // `events`). The homeserver served the page, so nothing is recorded
        // against the room.
        tracing::warn!(account_id = %account_id, room_id = %room_id, error = %err, "backfill: save cursor failed");
        return PageOutcome::Abandoned;
    }

    tracing::debug!(
        account_id = %account_id,
        room_id = %room_id,
        fetched,
        complete,
        "backfilled a page"
    );

    if fetched > 0 {
        PageOutcome::Paged
    } else {
        PageOutcome::Idle
    }
}

#[cfg(test)]
pub(crate) async fn assert_key_arrival_page(
    ctx: &PersistContext,
    room: &matrix_sdk::Room,
    event: TimelineEvent,
    watch: KeyArrivalWatch,
) {
    let written = write_page(
        ctx,
        room,
        &[event],
        PageStart::LiveEnd,
        watch,
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(written, Written::Complete { inserted: 1, .. }));
}

/// Exercise cursor retention against a blocked ledger and then retry.
#[cfg(test)]
pub(crate) async fn assert_replay_backoff(ctx: &PersistContext, room: &matrix_sdk::Room) {
    crate::megolm_replay::with_stalled_ledger(
        &ctx.store,
        ctx.account_id,
        Box::pin(assert_replay_page(ctx, room, false)),
    )
    .await;
    assert_replay_page(ctx, room, true).await;
}

#[cfg(test)]
pub(crate) async fn assert_replay_page(
    ctx: &PersistContext,
    room: &matrix_sdk::Room,
    succeeds: bool,
) {
    let params = BackfillParams::from_config(&SyncConfig::default());
    let gate = HomeserverGate::for_test();
    let cancel = CancellationToken::new();
    let page = || backfill_room_page(ctx, &params, &gate, room, None, &cancel);
    let cursor = || {
        ctx.store
            .get_room_backfill(ctx.account_id, room.room_id().as_str())
    };
    let outcome = page().await;
    if !succeeds {
        assert!(matches!(
            outcome,
            PageOutcome::Failed(PageFailure::StoreWrite)
        ));
        assert!(cursor().await.unwrap().is_none());
        return;
    }
    assert!(matches!(outcome, PageOutcome::Paged));
    assert_eq!(
        cursor()
            .await
            .unwrap()
            .unwrap()
            .oldest_seen_token
            .as_deref(),
        Some("next")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DECRYPTED_MESSAGE: &str =
        include_str!("../../../tests/fixtures/decryption/decrypted_message_event.json");
    const UTD_ENCRYPTED: &str =
        include_str!("../../../tests/fixtures/decryption/utd_encrypted_event.json");

    fn raw(json: &str) -> Raw<AnyTimelineEvent> {
        serde_json::from_str(json).expect("fixture")
    }

    /// Review finding (#1143): a row waiting for its batch or a backoff is
    /// re-checked at most every `AWAITING_RECHECK`, not after every ordinary
    /// page; a newly recorded hole is paged at once.
    #[test]
    fn waiting_gap_rows_are_rechecked_on_an_interval() {
        let idle = gaps::GapPass::default();
        let waiting = gaps::GapPass {
            awaiting_batch: true,
            ..gaps::GapPass::default()
        };
        let backing_off = gaps::GapPass {
            backing_off: true,
            ..gaps::GapPass::default()
        };
        let soon = gaps::AWAITING_RECHECK / 4;
        assert!(
            gaps_due(true, idle, Duration::ZERO),
            "a new hole goes first"
        );
        assert!(!gaps_due(false, idle, Duration::from_secs(3600)));
        for pass in [waiting, backing_off] {
            assert!(!gaps_due(false, pass, soon), "not after every page");
            assert!(gaps_due(false, pass, gaps::AWAITING_RECHECK));
        }
    }

    #[test]
    fn encrypted_event_is_routed_to_decryption() {
        assert!(needs_decryption(&raw(UTD_ENCRYPTED)));
    }

    #[test]
    fn plaintext_event_is_passed_through() {
        // The common case on an unencrypted room: no olm round-trip, straight to
        // `TimelineEvent::from_plaintext`.
        assert!(!needs_decryption(&raw(DECRYPTED_MESSAGE)));
    }

    #[test]
    fn redacted_encrypted_event_is_passed_through() {
        // A redacted `m.room.encrypted` has no ciphertext left to decrypt, so it
        // must take the plaintext arm rather than a doomed `decrypt_event` call.
        let redacted = json!({
            "type": "m.room.encrypted",
            "sender": "@alice:example.org",
            "event_id": "$redacted1:example.org",
            "origin_server_ts": 1_700_000_000_000_u64,
            "content": {},
            "unsigned": {
                "redacted_because": {
                    "type": "m.room.redaction",
                    "sender": "@alice:example.org",
                    "event_id": "$redaction1:example.org",
                    "origin_server_ts": 1_700_000_000_001_u64,
                    "content": {}
                }
            }
        });
        let raw: Raw<AnyTimelineEvent> = serde_json::from_value(redacted).expect("raw");
        assert!(!needs_decryption(&raw));
    }

    #[test]
    fn state_event_is_passed_through() {
        // Backfill pages state events too; only message-like encrypted events are
        // decryptable, so a state event must never reach `decrypt_event`.
        let raw: Raw<AnyTimelineEvent> = serde_json::from_value(json!({
            "type": "m.room.topic",
            "sender": "@alice:example.org",
            "event_id": "$topic1:example.org",
            "origin_server_ts": 1_700_000_000_000_u64,
            "state_key": "",
            "content": { "topic": "hello" }
        }))
        .expect("raw");
        assert!(!needs_decryption(&raw));
    }

    #[test]
    fn malformed_event_is_passed_through() {
        // Undeserializable JSON must not be mistaken for an encrypted event; it
        // falls through to `from_plaintext`, where the ingestion path logs and
        // skips it.
        let raw: Raw<AnyTimelineEvent> =
            serde_json::from_value(json!({ "nonsense": true })).expect("raw");
        assert!(!needs_decryption(&raw));
    }

    #[test]
    fn a_400_rejects_the_token_only_when_there_was_one() {
        assert_eq!(
            PageFailure::of_status(Some(400), true),
            PageFailure::Rejected
        );
        // No `from` means no token to reject: a 400 here is something else, and
        // dropping a (non-existent) token cannot fix it.
        assert_eq!(
            PageFailure::of_status(Some(400), false),
            PageFailure::Retryable
        );
    }

    #[test]
    fn a_refusal_is_inaccessible_with_or_without_a_token() {
        for had_token in [true, false] {
            assert_eq!(
                PageFailure::of_status(Some(403), had_token),
                PageFailure::Inaccessible
            );
            assert_eq!(
                PageFailure::of_status(Some(404), had_token),
                PageFailure::Inaccessible
            );
        }
    }

    #[test]
    fn slowness_and_server_errors_are_retryable() {
        // `None` is a failure with no response at all: a transport error, or the
        // SDK's own timeout (which `of` classifies as a timeout before this).
        for status in [None, Some(401), Some(429), Some(500), Some(502), Some(504)] {
            assert_eq!(
                PageFailure::of_status(status, true),
                PageFailure::Retryable,
                "status {status:?}"
            );
        }
    }

    #[test]
    fn retry_delay_doubles_from_a_minute_and_caps_at_an_hour() {
        let mins = |n| retry_delay(n).as_secs() / 60;
        assert_eq!([mins(1), mins(2), mins(3), mins(4)], [1, 2, 4, 8]);
        assert_eq!(retry_delay(7), RETRY_MAX, "64 minutes is capped at 60");
        assert_eq!(retry_delay(i32::MAX), RETRY_MAX, "no overflow");
        assert_eq!(
            retry_delay(0),
            RETRY_BASE,
            "a non-positive count is the base"
        );
    }

    /// The #741 loop: a page that keeps failing must never send the room back to
    /// its live end. It backs off on the same token, then parks. (A timeout is
    /// its own class since #1037, and parks by the same count: see below.)
    #[test]
    fn repeated_timeouts_back_off_then_park_without_dropping_the_token() {
        for prior in 0..PARK_AFTER - 1 {
            let record = failure_record(PageFailure::Retryable, prior, 0, 0);
            assert!(
                !record.clear_token,
                "failure {} dropped the token",
                prior + 1
            );
            assert!(!record.parked, "failure {} parked early", prior + 1);
            assert_eq!(record.retry_after, retry_delay(prior + 1));
        }
        let fifth = failure_record(PageFailure::Retryable, PARK_AFTER - 1, 0, 0);
        assert!(fifth.parked, "the fifth consecutive failure parks the room");
        assert!(!fifth.clear_token);
        assert_eq!(fifth.retry_after, PARK_FOR);
        // A parked room failing its daily retry stays parked.
        let again = failure_record(PageFailure::Retryable, PARK_AFTER + 3, 0, 0);
        assert!(again.parked && !again.clear_token);
        assert_eq!(again.retry_after, PARK_FOR);
    }

    #[test]
    fn a_timeout_waits_out_the_gate_hold_and_doubles_to_an_hour() {
        let mins = |n| timeout_retry_delay(n).as_secs() / 60;
        assert_eq!([mins(1), mins(2), mins(3), mins(4)], [15, 30, 60, 60]);
        assert_eq!(timeout_retry_delay(0), TIMEOUT_HOLD, "never under the hold");
        assert_eq!(timeout_retry_delay(i32::MAX), RETRY_MAX, "no overflow");
    }

    /// #1037: the delay follows the timeout streak, which a slow page does not
    /// reset, not the consecutive failure count, which it does. A room that
    /// pages slowly between timeouts is never parked; one that only times out
    /// parks as before.
    #[test]
    fn a_timeout_backs_off_by_its_streak_and_parks_only_without_progress() {
        // The 2026-11-06 shape: a slow page between every timeout, so `prior` is
        // always 0, but the streak grows.
        for streak in 0..6 {
            let record = failure_record(PageFailure::TimedOut, 0, 0, streak);
            assert_eq!(record.kind, "timed_out");
            assert!(record.timed_out);
            assert!(!record.parked, "timeout {} parked", streak + 1);
            assert!(!record.clear_token);
            assert_eq!(record.retry_after, timeout_retry_delay(streak + 1));
        }
        // With no page in between, the failure count parks it as before.
        let fifth = failure_record(PageFailure::TimedOut, PARK_AFTER - 1, 0, PARK_AFTER - 1);
        assert!(fifth.parked && fifth.timed_out && !fifth.clear_token);
        assert_eq!(fifth.retry_after, PARK_FOR);
        // Other failures neither extend the streak nor wait out the hold.
        let other = failure_record(PageFailure::Retryable, 0, 0, 3);
        assert!(!other.timed_out);
        assert_eq!(other.retry_after, retry_delay(1));
    }

    /// A page the store could not fully write is retried on the same token,
    /// backing off like a retryable homeserver failure, then parked.
    #[test]
    fn a_store_write_failure_backs_off_on_the_same_token_then_parks() {
        let first = failure_record(PageFailure::StoreWrite, 0, 0, 0);
        assert_eq!(first.kind, "store_write");
        assert!(!first.clear_token && !first.parked && !first.timed_out);
        assert_eq!(first.retry_after, retry_delay(1));
        let fifth = failure_record(PageFailure::StoreWrite, PARK_AFTER - 1, 0, 0);
        assert!(fifth.parked && !fifth.clear_token);
        assert_eq!(fifth.retry_after, PARK_FOR);
    }

    #[test]
    fn a_rejected_token_restarts_from_the_live_end_at_once() {
        let record = failure_record(PageFailure::Rejected, 0, 0, 0);
        assert!(record.clear_token);
        assert!(!record.parked);
        assert_eq!(record.retry_after, Duration::ZERO);
        assert_eq!(record.kind, "rejected");
    }

    /// The pages back down to a rejected depth succeed, so `prior` is 0 again by
    /// the time the token there is rejected a second time. Only the rejection
    /// count stops the walk-back from repeating every sweep.
    #[test]
    fn a_second_rejection_parks_the_room_and_still_drops_the_token() {
        let record = failure_record(PageFailure::Rejected, 0, 1, 0);
        assert!(record.clear_token, "the rejected token is still worthless");
        assert!(record.parked);
        assert_eq!(record.retry_after, PARK_FOR);
        assert_eq!(record.kind, "rejected");
    }

    #[test]
    fn an_inaccessible_room_parks_on_the_first_refusal() {
        let record = failure_record(PageFailure::Inaccessible, 0, 0, 0);
        assert!(record.parked);
        assert!(!record.clear_token);
        assert_eq!(record.retry_after, PARK_FOR);
    }

    /// Classification against real SDK errors from a stand-in homeserver: the
    /// status rule above is only as good as what `as_client_api_error` reports
    /// for the bodies a homeserver (or the proxy in front of it) actually sends.
    mod against_a_homeserver {
        use std::net::SocketAddr;
        use std::sync::atomic::AtomicUsize;

        use axum::http::StatusCode;
        use axum::routing::get;
        use axum::{Json, Router};
        use matrix_sdk::ruma::RoomId;

        use super::*;
        use crate::homeserver_gate::{GateError, Outcome};

        const MESSAGES: &str = "/_matrix/client/v3/rooms/{room_id}/messages";

        async fn serve(router: Router) -> SocketAddr {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            addr
        }

        /// A client with a session, so `/messages` (which requires
        /// authentication) is actually sent rather than failing locally. Built
        /// with the SDK's default request config, so the tests exercise the
        /// retry setting `send_page` applies per request, not one set here.
        async fn client_for(addr: SocketAddr) -> Client {
            use matrix_sdk::authentication::matrix::MatrixSession;
            use matrix_sdk::store::RoomLoadSettings;
            use matrix_sdk::{SessionMeta, SessionTokens};

            let client = Client::builder()
                .homeserver_url(format!("http://{addr}"))
                .server_versions([matrix_sdk::ruma::api::MatrixVersion::V1_11])
                .build()
                .await
                .expect("client against the stand-in homeserver");
            client
                .matrix_auth()
                .restore_session(
                    MatrixSession {
                        meta: SessionMeta {
                            user_id: matrix_sdk::ruma::UserId::parse("@backfill:localhost")
                                .expect("test user id"),
                            device_id: "BACKFILLDEV".into(),
                        },
                        tokens: SessionTokens {
                            access_token: "backfill-token".to_owned(),
                            refresh_token: None,
                        },
                    },
                    RoomLoadSettings::default(),
                )
                .await
                .expect("restore a session so the request is sent");
            client
        }

        /// Page once against `router` and classify the failure.
        async fn classify(router: Router, from: Option<&str>, timeout: Duration) -> PageFailure {
            let client = client_for(serve(router).await).await;
            let room_id = RoomId::parse("!room:localhost").expect("room id");
            let mut request = get_message_events::v3::Request::backward(room_id);
            request.from = from.map(str::to_owned);
            let err = send_page(&client, request, timeout)
                .await
                .expect_err("the stand-in only fails");
            PageFailure::of(&err, from.is_some())
        }

        /// Page once against `router` and report what the homeserver gate
        /// (ADR 0122) learns from the failure.
        async fn gate_outcome(router: Router, timeout: Duration) -> Outcome {
            let client = client_for(serve(router).await).await;
            let request = get_message_events::v3::Request::backward(
                RoomId::parse("!room:localhost").expect("room id"),
            );
            send_page(&client, request, timeout)
                .await
                .expect_err("the stand-in only fails")
                .outcome()
        }

        fn answering(status: StatusCode, body: serde_json::Value) -> Router {
            Router::new().route(
                MESSAGES,
                get(move || {
                    let body = body.clone();
                    async move { (status, Json(body)) }
                }),
            )
        }

        #[tokio::test]
        async fn synapse_rejecting_a_stream_token_is_rejected() {
            let router = answering(
                StatusCode::BAD_REQUEST,
                json!({ "errcode": "M_UNKNOWN", "error": "Invalid stream token" }),
            );
            let failure = classify(router, Some("t1-2_0_0"), Duration::from_secs(5)).await;
            assert_eq!(failure, PageFailure::Rejected);
        }

        #[tokio::test]
        async fn not_in_the_room_is_inaccessible() {
            let router = answering(
                StatusCode::FORBIDDEN,
                json!({ "errcode": "M_FORBIDDEN", "error": "User not in room" }),
            );
            let failure = classify(router, Some("t1-2_0_0"), Duration::from_secs(5)).await;
            assert_eq!(failure, PageFailure::Inaccessible);
        }

        /// A proxy's HTML 502 is retryable, and is sent exactly once: with the
        /// SDK's default config it would be retried with backoff inside the page
        /// timeout, each retry adding upstream work.
        #[tokio::test]
        async fn a_proxy_502_is_retryable_and_not_retried_by_the_sdk() {
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&hits);
            let router = Router::new().route(
                MESSAGES,
                get(move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                    async { (StatusCode::BAD_GATEWAY, "<html>502 Bad Gateway</html>") }
                }),
            );
            // Bounded so a regression fails fast instead of hanging: the SDK's
            // default retries a 5xx for up to 15 minutes.
            let failure = tokio::time::timeout(
                Duration::from_secs(10),
                classify(router, Some("t1-2_0_0"), Duration::from_secs(5)),
            )
            .await
            .expect("the SDK kept retrying the 502");
            assert_eq!(failure, PageFailure::Retryable);
            assert_eq!(hits.load(Ordering::SeqCst), 1, "the SDK retried the page");
        }

        #[tokio::test]
        async fn the_gate_counts_a_5xx_or_429_as_overload_and_another_4xx_as_neither() {
            let busy = json!({ "errcode": "M_LIMIT_EXCEEDED", "error": "slow down" });
            for (status, expected) in [
                (StatusCode::TOO_MANY_REQUESTS, Outcome::Overloaded),
                (StatusCode::INTERNAL_SERVER_ERROR, Outcome::Overloaded),
                (StatusCode::BAD_REQUEST, Outcome::Refused),
                (StatusCode::FORBIDDEN, Outcome::Refused),
            ] {
                let outcome =
                    gate_outcome(answering(status, busy.clone()), Duration::from_secs(5)).await;
                assert_eq!(outcome, expected, "{status}");
            }
        }

        #[tokio::test]
        async fn the_gate_counts_a_proxy_html_502_as_overload() {
            let router = Router::new().route(
                MESSAGES,
                get(|| async { (StatusCode::BAD_GATEWAY, "<html>502 Bad Gateway</html>") }),
            );
            assert_eq!(
                gate_outcome(router, Duration::from_secs(5)).await,
                Outcome::Overloaded
            );
        }

        fn hung() -> Router {
            Router::new().route(
                MESSAGES,
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    StatusCode::OK
                }),
            )
        }

        #[tokio::test]
        async fn the_gate_counts_the_sdk_timeout_as_a_timeout() {
            assert_eq!(
                gate_outcome(hung(), Duration::from_millis(200)).await,
                Outcome::TimedOut
            );
        }

        /// The 2026-10-17 shape (ADR 0122 Consequences): two pages time out
        /// together, so the limit halves once, but both slots are held and no
        /// background request of any kind is admitted until the hold expires.
        #[tokio::test]
        async fn two_hung_pages_shut_the_gate_for_every_background_caller() {
            let client = client_for(serve(hung()).await).await;
            let gate = HomeserverGate::for_test();
            let page = || {
                let request = get_message_events::v3::Request::backward(
                    RoomId::parse("!room:localhost").expect("room id"),
                );
                let timeout = Duration::from_millis(200);
                gate.call(timeout, send_page(&client, request, timeout))
            };
            let (a, b) = tokio::join!(page(), page());
            assert!(matches!(a, Err(_) | Ok(Err(_))) && matches!(b, Err(_) | Ok(Err(_))));
            let snapshot = gate.snapshot();
            assert_eq!((snapshot.limit, snapshot.held), (1, 2), "{snapshot:?}");
            assert!(gate.try_acquire(Duration::from_secs(15)).is_none());
        }

        /// The #741 trigger: a homeserver that never answers in time. The SDK's
        /// own timeout fires (no response, so no status) and the page is a
        /// timeout, retried on the same token, not a rejection.
        #[tokio::test]
        async fn a_hung_page_is_a_timeout_even_with_a_token() {
            let router = Router::new().route(
                MESSAGES,
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    StatusCode::OK
                }),
            );
            let failure = classify(router, Some("t1-2_0_0"), Duration::from_millis(200)).await;
            assert_eq!(failure, PageFailure::TimedOut);
            assert!(!failure_record(failure, 0, 0, 0).clear_token);
        }
    }
}
