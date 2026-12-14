//! `/space [name]` (ADR 0135, PR 3 of issue 624): browse a joined
//! space's direct children, ask Axon to fill in unjoined ones from the space
//! directory, show that crawl's progress, and preview one unjoined child from
//! `/discovery` before an explicit join.
//!
//! Browsing never selects a room or joins one. Enter on a joined child opens
//! it; Enter on an unjoined child opens its preview; Enter in the preview
//! joins through the existing `/join` flow, with the space's account and the
//! child link's `via` servers.
//!
//! Discovered summaries stay separate from synced state. A child the
//! account's room list contains is titled from that list, and its discovered
//! fields are ignored (ADR 0128 decision 1).
//!
//! The find shortcut filters the loaded children by title, alias, or Matrix
//! ID, with the same prompt conventions as the `/whereami` member filter.
//!
//! All reads are local to Axon. A walk's first page asks for enrichment; the
//! server decides whether a crawl is due, so re-reads cannot drive homeserver
//! traffic. Freshness comes from `room_details.changed` (`space_hierarchy`
//! for the space, `discovery` for the previewed room), `m.space.child`
//! events, reconnect, and explicit refresh. Successful reads do not poll.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use uuid::Uuid;

use super::room_actions::{PendingRoomAction, RoomActionKind};
use super::room_info::{
    fold_match_key, format_datetime, refresh_note, styled_line, wrap_styled_line,
    MEMBER_FILTER_MAX_CHARS,
};
use super::{App, Mode, PopupKind, RoomKey, Status};
use crate::api::{
    AxonClient, CrawlOutcome, DetailRefreshState, DiscoveredRoomDto, DiscoverySource,
    DiscoveryStatus, DiscoverySupport, HierarchyReadError, RoomDetailSource, RoomDiscoveryDto,
    RoomDto, SpaceChildRow, SpaceChildrenPage, SpaceDiscoveryDto, SPACE_CHILDREN_PAGE_SIZE,
};
use crate::config::{ColorScheme, TimeFormat};
use crate::keymap::popup_filter_text_char;
use crate::wrap::{rich_lines_to_spans, wrap_rich_lines, RichSpan};

/// The popup stops loading more pages once it holds this many children.
/// Re-reads walk back to the loaded count, so the cap also bounds them.
pub(crate) const MAX_LOADED_CHILDREN: usize = 1_000;
/// Budgets for one walk: the bytes and time of re-reading a full list.
const WALK_MAX_BYTES: usize = 16 * 1024 * 1024;
const WALK_MAX_PAGES: usize = 40;
const WALK_TIMEOUT: Duration = Duration::from_secs(60);
const CURSOR_MAX_BYTES: usize = 4096;
/// Failed reads retry after 30 seconds, doubling to four minutes, as
/// `/whereami` does.
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const MAX_FAILURES: u8 = 4;
/// A server backoff deadline is re-read once it passes, no sooner than five
/// seconds and no later than thirty minutes from now.
const DEADLINE_MIN: Duration = Duration::from_secs(5);
const DEADLINE_MAX: Duration = Duration::from_secs(30 * 60);
/// Routing servers sent with a join, as Axon's own summary request does.
const MAX_VIA: usize = 3;

/// One source's scheduling. A running request keeps at most one pending
/// invalidation; a failure waits out its backoff before the next attempt.
#[derive(Debug, Default)]
struct Read {
    request: Option<u64>,
    dirty: bool,
    retry_at: Option<Instant>,
    failures: u8,
    reconnect_bypassed: bool,
}

impl Read {
    /// A read that should start as soon as it may.
    fn pending() -> Self {
        Self {
            dirty: true,
            ..Self::default()
        }
    }

    fn may_start(&self, now: Instant) -> bool {
        self.request.is_none() && self.retry_at.is_none_or(|at| now >= at)
    }

    fn begin(&mut self, generation: u64, now: Instant) {
        if self.retry_at.is_some_and(|at| now >= at) {
            self.reconnect_bypassed = false;
        }
        self.request = Some(generation);
        self.dirty = false;
        self.retry_at = None;
    }

    fn succeed(&mut self) {
        self.request = None;
        self.failures = 0;
        self.retry_at = None;
        self.reconnect_bypassed = false;
    }

    /// A 404 is an older Axon: retrying will not help, so nothing is
    /// scheduled until reopen, reconnect, refresh, or a notification.
    fn fail(&mut self, error: &ReadError, now: Instant) {
        self.request = None;
        if error.unsupported {
            self.failures = 0;
            self.retry_at = None;
            return;
        }
        self.failures = self.failures.saturating_add(1).min(MAX_FAILURES);
        self.retry_at = Some(now + RETRY_INTERVAL * (1 << (self.failures - 1)));
    }

    fn cancel(&mut self) {
        self.request = None;
        self.dirty = false;
    }

    /// Reconnect may skip one backoff window per failure streak.
    fn reconnect(&mut self) {
        if self.retry_at.is_some() && !self.reconnect_bypassed {
            self.retry_at = None;
            self.reconnect_bypassed = true;
        }
        self.dirty = true;
    }

    /// Reopening and explicit refresh retry at once and start the ladder over.
    fn reset(&mut self) {
        self.retry_at = None;
        self.failures = 0;
        self.reconnect_bypassed = false;
        self.dirty = true;
    }
}

/// Why a read produced nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReadError {
    message: String,
    /// HTTP 404: this Axon predates the endpoint.
    unsupported: bool,
    /// The pages cycle: loading more would only repeat them.
    repeated_cursor: bool,
}

impl ReadError {
    fn invalid(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            unsupported: false,
            repeated_cursor: false,
        }
    }

    fn repeated_cursor() -> Self {
        Self {
            repeated_cursor: true,
            ..Self::invalid("space hierarchy repeated a cursor")
        }
    }
}

impl From<HierarchyReadError> for ReadError {
    fn from(err: HierarchyReadError) -> Self {
        let unsupported = matches!(&err, HierarchyReadError::Other(err) if err.is_not_found());
        Self {
            message: err.to_string(),
            unsupported,
            repeated_cursor: false,
        }
    }
}

impl From<crate::api::ApiError> for ReadError {
    fn from(err: crate::api::ApiError) -> Self {
        Self {
            unsupported: err.is_not_found(),
            message: err.to_string(),
            repeated_cursor: false,
        }
    }
}

/// The loaded part of a space's child list, in MSC1772 order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChildList {
    pub(crate) rows: Vec<SpaceChildRow>,
    pub(crate) next_cursor: Option<String>,
    pub(crate) total: u64,
    pub(crate) crawl: SpaceDiscoveryDto,
    /// Cursors this list has already followed. A page naming one again
    /// would page in a circle, adding no rows.
    pub(crate) followed: HashSet<String>,
}

#[derive(Debug)]
pub(crate) struct ChildPreview {
    pub(crate) room_id: String,
    read: Read,
    pub(crate) value: Option<RoomDiscoveryDto>,
    pub(crate) error: Option<ReadError>,
    /// When a summary's backoff ends, so one read can resume it.
    deadline: Option<Instant>,
}

#[derive(Debug)]
pub(crate) struct SpaceChildrenState {
    /// The space and the account that browses it.
    pub(crate) key: RoomKey,
    pub(crate) list: Option<ChildList>,
    read: Read,
    pub(crate) error: Option<ReadError>,
    /// The selection reached the last loaded row while more remain.
    more_wanted: bool,
    /// The list read in flight, so the header can say which one.
    loading: Option<ListReadKind>,
    /// When a failed crawl's backoff ends, so one enrich read can resume it.
    crawl_deadline: Option<CrawlDeadline>,
    /// The `next_attempt_at` the last fired deadline was for, and how many
    /// deadlines in a row fired for it. An answer with that same time means
    /// Axon did not start the crawl (it may have nothing to discover), so
    /// the next deadline backs off like a failed read.
    crawl_retry: Option<(i64, u8)>,
    /// The highlighted child, by room ID, so a re-read keeps it. Always a
    /// row that matches the filter, once `sync_selection` has run.
    pub(crate) selected: Option<String>,
    pub(crate) preview: Option<ChildPreview>,
    /// Narrows the loaded rows by title, alias, or room ID. Empty shows all.
    /// Kept while a preview is open and across re-reads; reopening clears it.
    pub(crate) filter: String,
    /// The filter prompt is taking keystrokes. Movement keys still move the
    /// selection.
    pub(crate) filter_editing: bool,
}

impl SpaceChildrenState {
    fn new(key: RoomKey) -> Self {
        let read = Read::pending();
        Self {
            key,
            list: None,
            read,
            error: None,
            more_wanted: false,
            loading: None,
            crawl_deadline: None,
            crawl_retry: None,
            selected: None,
            preview: None,
            filter: String::new(),
            filter_editing: false,
        }
    }

    fn rows(&self) -> &[SpaceChildRow] {
        self.list.as_ref().map_or(&[], |list| list.rows.as_slice())
    }

    fn row(&self, room_id: &str) -> Option<&SpaceChildRow> {
        self.rows().iter().find(|row| row.room_id == room_id)
    }

    fn can_load_more(&self) -> bool {
        self.list
            .as_ref()
            .is_some_and(|list| list.next_cursor.is_some() && list.rows.len() < MAX_LOADED_CHILDREN)
    }

    /// The query as matching uses it: folded, or `None` when there is none.
    fn folded_filter(&self) -> Option<String> {
        let query = self.filter.trim();
        (!query.is_empty()).then(|| fold_match_key(query))
    }

    /// Indices into `rows()` of the children the filter keeps, in order.
    fn visible(&self, rooms: &[RoomDto]) -> Vec<usize> {
        if self.folded_filter().is_none() {
            return (0..self.rows().len()).collect();
        }
        self.visible_in(&joined_rooms(rooms, self.key.account_id))
    }

    /// [`Self::visible`] with the account's joined rooms already indexed.
    fn visible_in(&self, joined: &JoinedRooms<'_>) -> Vec<usize> {
        let rows = self.rows();
        let Some(query) = self.folded_filter() else {
            return (0..rows.len()).collect();
        };
        rows.iter()
            .enumerate()
            .filter(|(_, row)| child_matches(joined, row, &query))
            .map(|(index, _)| index)
            .collect()
    }

    /// Keep the selection on a visible child: the current one while the
    /// filter keeps it, otherwise the first match.
    fn sync_selection(&mut self, rooms: &[RoomDto]) -> Vec<usize> {
        let visible = self.visible(rooms);
        let rows = self.rows();
        let kept = self
            .selected
            .as_ref()
            .is_some_and(|id| visible.iter().any(|&index| &rows[index].room_id == id));
        if !kept {
            self.selected = visible.first().map(|&index| rows[index].room_id.clone());
        }
        visible
    }
}

/// One account's joined rooms by room ID: the room list, indexed once per
/// frame or key so each child row is not a search of every room.
type JoinedRooms<'a> = HashMap<&'a str, &'a RoomDto>;

fn joined_rooms(rooms: &[RoomDto], account_id: Uuid) -> JoinedRooms<'_> {
    rooms
        .iter()
        .filter(|room| room.account_id == account_id)
        .map(|room| (room.room_id.as_str(), room))
        .collect()
}

/// Whether `row` matches a folded query, by the title the popup shows, its
/// canonical alias (synced for a joined child, discovered otherwise), or its
/// room ID. Case and Latin accents are ignored, as in `/whereami`.
fn child_matches(joined: &JoinedRooms<'_>, row: &SpaceChildRow, query: &str) -> bool {
    let hit = |text: &str| fold_match_key(text).contains(query);
    let listed = joined.get(row.room_id.as_str()).copied();
    let alias = match listed {
        Some(room) => room.canonical_alias.as_deref(),
        None => available(row.discovered.as_ref())
            .filter(|_| !row.joined)
            .and_then(|d| d.canonical_alias.as_deref()),
    };
    hit(&row_title(listed, row)) || hit(&row.room_id) || alias.is_some_and(hit)
}

#[derive(Debug, Default)]
pub(crate) struct SpaceChildrenCache {
    pub(crate) state: Option<SpaceChildrenState>,
    generation: u64,
    list_abort: Option<AbortHandle>,
    preview_abort: Option<AbortHandle>,
    /// `None` until the main loop wires the channel (and in unit tests).
    pub(crate) tx: Option<mpsc::UnboundedSender<SpaceChildrenOutcome>>,
}

impl SpaceChildrenCache {
    fn abort_list(&mut self) {
        if let Some(abort) = self.list_abort.take() {
            abort.abort();
        }
        if let Some(state) = self.state.as_mut() {
            state.read.cancel();
            state.loading = None;
        }
    }

    fn abort_preview(&mut self) {
        if let Some(abort) = self.preview_abort.take() {
            abort.abort();
        }
        if let Some(preview) = self.state.as_mut().and_then(|s| s.preview.as_mut()) {
            preview.read.cancel();
        }
    }
}

/// One completed read, matched to its request before it applies.
#[derive(Debug)]
pub(crate) enum SpaceChildrenOutcome {
    List {
        key: RoomKey,
        generation: u64,
        kind: ListReadKind,
        result: Result<ChildList, ReadError>,
    },
    Preview {
        key: RoomKey,
        room_id: String,
        generation: u64,
        result: Result<RoomDiscoveryDto, ReadError>,
    },
}

/// Which list read an outcome answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListReadKind {
    /// Re-read from the first page until the loaded count is covered.
    Walk,
    /// Append the page after the loaded rows.
    More,
}

/// Check one page against the space it was asked for and return its cursor.
fn check_page(key: &RoomKey, page: &SpaceChildrenPage) -> Result<Option<String>, ReadError> {
    if page.room_id != key.room_id || page.children.len() > SPACE_CHILDREN_PAGE_SIZE {
        return Err(ReadError::invalid("invalid space hierarchy page"));
    }
    if page.children.iter().any(|child| {
        child.parent_room_id != key.room_id || ruma::RoomId::parse(&child.room_id).is_err()
    }) {
        return Err(ReadError::invalid("invalid space hierarchy child"));
    }
    match &page.next_cursor {
        Some(next)
            if next.is_empty()
                || next.len() > CURSOR_MAX_BYTES
                || next.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            Err(ReadError::invalid("invalid space hierarchy cursor"))
        }
        next => Ok(next.clone()),
    }
}

/// Append the rows not already listed, stopping at [`MAX_LOADED_CHILDREN`]:
/// a page read at 999 rows, or a walk that ends past its target, must not
/// take the list over the cap.
fn append_rows(rows: &mut Vec<SpaceChildRow>, seen: &mut HashSet<String>, new: Vec<SpaceChildRow>) {
    for row in new {
        if rows.len() >= MAX_LOADED_CHILDREN {
            break;
        }
        if seen.insert(row.room_id.clone()) {
            rows.push(row);
        }
    }
}

/// Re-read from the first page until `target` children are covered or the
/// list ends. Only the first page asks for enrichment. The list is replaced
/// only when the walk finishes, so a failed re-read keeps the last one.
/// Running out of pages, bytes, or time before covering `target` is a
/// failure, not a shorter list: a refresh must not drop the loaded tail.
async fn walk_children(
    client: &AxonClient,
    key: &RoomKey,
    target: usize,
) -> Result<ChildList, ReadError> {
    tokio::time::timeout(WALK_TIMEOUT, async {
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut remaining = WALK_MAX_BYTES;
        for page_number in 0..WALK_MAX_PAGES {
            let (page, bytes) = client
                .space_children_page(
                    key.account_id,
                    &key.room_id,
                    cursor.as_deref(),
                    page_number == 0,
                    remaining,
                )
                .await?;
            remaining = remaining.saturating_sub(bytes);
            let next = check_page(key, &page)?;
            append_rows(&mut rows, &mut seen, page.children);
            let list = ChildList {
                rows: Vec::new(),
                next_cursor: next.clone(),
                total: page.total_children,
                crawl: page.discovery,
                followed: HashSet::new(),
            };
            let Some(next) = next.filter(|_| rows.len() < target) else {
                return Ok(ChildList {
                    rows,
                    followed: cursors,
                    ..list
                });
            };
            if !cursors.insert(next.clone()) {
                return Err(ReadError::repeated_cursor());
            }
            if page_number + 1 == WALK_MAX_PAGES {
                // Axon's pages are full until the last, so 40 pages cover
                // 2,000 children; only short or repeating pages get here.
                return Err(ReadError::invalid(
                    "space hierarchy read reached its page limit",
                ));
            }
            cursor = Some(next);
        }
        unreachable!("the last page returns")
    })
    .await
    .unwrap_or_else(|_| Err(ReadError::invalid("space hierarchy read timed out")))
}

/// The page after the loaded rows, without enrichment. `followed` holds the
/// cursors the loaded list already used; a page naming one, or `cursor`
/// itself, fails like a walk's repeat would.
async fn next_children_page(
    client: &AxonClient,
    key: &RoomKey,
    cursor: &str,
    followed: &HashSet<String>,
) -> Result<ChildList, ReadError> {
    let (page, _) = client
        .space_children_page(
            key.account_id,
            &key.room_id,
            Some(cursor),
            false,
            WALK_MAX_BYTES,
        )
        .await?;
    let next = check_page(key, &page)?;
    if next
        .as_deref()
        .is_some_and(|next| next == cursor || followed.contains(next))
    {
        return Err(ReadError::repeated_cursor());
    }
    Ok(ChildList {
        rows: page.children,
        next_cursor: next,
        total: page.total_children,
        crawl: page.discovery,
        followed: HashSet::new(),
    })
}

/// Clamp a server-clock deadline into a local one-shot re-read.
fn deadline_after(at_ms: i64, now: Instant, now_ms: i64) -> Instant {
    let wait = Duration::from_millis(u64::try_from(at_ms.saturating_sub(now_ms)).unwrap_or(0));
    now + wait.clamp(DEADLINE_MIN, DEADLINE_MAX)
}

#[derive(Debug, Clone, Copy)]
struct CrawlDeadline {
    at: Instant,
    /// The server's `next_attempt_at` this deadline waits for.
    attempt_at: i64,
}

/// A failed or paused crawl that nothing is running resumes on the next
/// enrich read after its backoff. Running crawls announce their end.
fn crawl_deadline(crawl: &SpaceDiscoveryDto, now: Instant, now_ms: i64) -> Option<CrawlDeadline> {
    if crawl.state != DetailRefreshState::Idle
        || !matches!(
            crawl.outcome,
            Some(CrawlOutcome::Failed | CrawlOutcome::InProgress)
        )
    {
        return None;
    }
    crawl.next_attempt_at.map(|attempt_at| CrawlDeadline {
        at: deadline_after(attempt_at, now, now_ms),
        attempt_at,
    })
}

impl SpaceChildrenState {
    /// Arm the deadline a list answer asks for. If a deadline already fired
    /// for this same `next_attempt_at`, the enrich read it started did not
    /// move the crawl, so wait 30 seconds, doubling to four minutes, rather
    /// than re-walking the list every five seconds while the popup is open.
    fn arm_crawl_deadline(&mut self, crawl: &SpaceDiscoveryDto, now: Instant, now_ms: i64) {
        let Some(mut deadline) = crawl_deadline(crawl, now, now_ms) else {
            self.crawl_deadline = None;
            self.crawl_retry = None;
            return;
        };
        match self.crawl_retry {
            Some((attempt_at, fired)) if attempt_at == deadline.attempt_at => {
                let backoff = now + RETRY_INTERVAL * (1 << (fired - 1));
                deadline.at = deadline.at.max(backoff);
            }
            _ => self.crawl_retry = None,
        }
        self.crawl_deadline = Some(deadline);
    }

    /// A deadline fired: re-read, and remember it in case nothing changes.
    fn fire_crawl_deadline(&mut self, deadline: CrawlDeadline) {
        let fired = match self.crawl_retry {
            Some((attempt_at, fired)) if attempt_at == deadline.attempt_at => {
                fired.saturating_add(1).min(MAX_FAILURES)
            }
            _ => 1,
        };
        self.crawl_retry = Some((deadline.attempt_at, fired));
        self.read.dirty = true;
    }
}

fn summary_deadline(value: &RoomDiscoveryDto, now: Instant, now_ms: i64) -> Option<Instant> {
    if !value.eligible || value.refresh.state != DetailRefreshState::Idle {
        return None;
    }
    value
        .refresh
        .next_attempt_at
        .map(|at| deadline_after(at, now, now_ms))
}

/// The preview has a current answer; space-directory frames cannot add one.
fn preview_is_settled(preview: &ChildPreview, now_ms: i64) -> bool {
    preview
        .value
        .as_ref()
        .and_then(|value| value.discovered.as_ref())
        .is_some_and(|discovered| discovered.expires_at > now_ms)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Up to [`MAX_VIA`] distinct valid server names from a child link.
fn join_via(via: &[String]) -> Vec<String> {
    let mut servers: Vec<String> = Vec::new();
    for server in via {
        if servers.len() == MAX_VIA {
            break;
        }
        if ruma::ServerName::parse(server).is_ok() && !servers.contains(server) {
            servers.push(server.clone());
        }
    }
    servers
}

impl App {
    /// `/space [name]`. Without an argument: the focused space header,
    /// then the selected room when it is a space, then its sidebar parent.
    pub(crate) fn show_space_children(&mut self, target: Option<&str>) {
        let key = match target.map(str::trim).filter(|t| !t.is_empty()) {
            Some(target) => match self.resolve_space_target(target) {
                Ok(key) => key,
                Err(message) => {
                    self.status = Status::Info(message);
                    return;
                }
            },
            None => match self.default_children_space() {
                Some(key) => key,
                None => {
                    self.status =
                        Status::Info("focus a space or name one before using /space".to_owned());
                    return;
                }
            },
        };
        self.open_space_children(key);
    }

    fn joined_space_room(&self, key: &RoomKey) -> Option<&RoomDto> {
        self.rooms.rooms.iter().find(|room| {
            room.room_type.as_deref() == Some("m.space")
                && room.account_id == key.account_id
                && room.room_id == key.room_id
        })
    }

    fn default_children_space(&self) -> Option<RoomKey> {
        if let Some(focus) = self
            .spaces
            .focus
            .as_ref()
            .filter(|key| self.joined_space_room(key).is_some())
        {
            return Some(focus.clone());
        }
        let index = self.rooms.selected?;
        let room = self.rooms.rooms.get(index)?;
        if room.room_type.as_deref() == Some("m.space") {
            return Some(RoomKey::from(room));
        }
        self.room_parent_key(index)
    }

    /// Joined spaces in the active account filter, by room ID, alias, title,
    /// or name; then by a unique prefix of the title or alias.
    fn resolve_space_target(&self, target: &str) -> Result<RoomKey, String> {
        let account = self.active_account_filter();
        let spaces: Vec<&RoomDto> = self
            .rooms
            .rooms
            .iter()
            .filter(|room| {
                room.room_type.as_deref() == Some("m.space")
                    && account.is_none_or(|id| id == room.account_id)
            })
            .collect();
        let lower = target.to_lowercase();
        let exact: Vec<&RoomDto> = spaces
            .iter()
            .copied()
            .filter(|room| {
                room.room_id == target
                    || room.canonical_alias.as_deref() == Some(target)
                    || room.title().to_lowercase() == lower
                    || room.name.as_deref().map(str::to_lowercase).as_deref() == Some(&lower)
            })
            .collect();
        let matches = if exact.is_empty() {
            spaces
                .iter()
                .copied()
                .filter(|room| {
                    room.title().to_lowercase().starts_with(&lower)
                        || room
                            .canonical_alias
                            .as_deref()
                            .is_some_and(|alias| alias.to_lowercase().starts_with(&lower))
                })
                .collect()
        } else {
            exact
        };
        match matches.as_slice() {
            [room] => Ok(RoomKey::from(*room)),
            [] => Err(format!("space not found: {target}")),
            rooms => Err(format!(
                "space name is ambiguous: {}",
                rooms
                    .iter()
                    .map(|room| room.title())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Spaces `/space` completes: titles in the active account filter.
    pub(crate) fn space_completion_candidates(&self, prefix: &str) -> Vec<String> {
        let account = self.active_account_filter();
        let lower = prefix.to_lowercase();
        let mut titles: Vec<String> = self
            .rooms
            .rooms
            .iter()
            .filter(|room| {
                room.room_type.as_deref() == Some("m.space")
                    && account.is_none_or(|id| id == room.account_id)
                    && room.title().to_lowercase().starts_with(&lower)
            })
            .map(|room| room.title().to_owned())
            .collect();
        titles.sort_by_key(|title| title.to_lowercase());
        titles.dedup();
        titles
    }

    /// Open the popup on `key`. Reopening the same space keeps its rows and
    /// selection on screen while every read retries at once.
    pub(crate) fn open_space_children(&mut self, key: RoomKey) {
        self.space_children.abort_list();
        self.space_children.abort_preview();
        match self.space_children.state.as_mut() {
            Some(state) if state.key == key => {
                state.read.reset();
                state.error = None;
                state.preview = None;
                state.more_wanted = false;
                state.crawl_deadline = None;
                state.crawl_retry = None;
                // Like `/whereami`, opening again starts from the full list.
                state.filter.clear();
                state.filter_editing = false;
            }
            _ => self.space_children.state = Some(SpaceChildrenState::new(key)),
        }
        self.popup_scroll = 0;
        self.mode = Mode::Popup(PopupKind::SpaceChildren);
        self.start_space_children_reads(Instant::now());
    }

    pub(crate) fn space_children_popup_is_open(&self) -> bool {
        matches!(self.mode, Mode::Popup(PopupKind::SpaceChildren))
    }

    /// Main-loop tick: cancel work for a closed popup, fire due deadlines,
    /// and start ready reads.
    pub(crate) fn poll_space_children(&mut self, now: Instant) {
        if self.space_children.state.is_none() {
            return;
        }
        if !self.space_children_popup_is_open() {
            self.cancel_space_children();
            return;
        }
        if let Some(state) = self.space_children.state.as_mut() {
            if let Some(deadline) = state.crawl_deadline.filter(|d| now >= d.at) {
                state.crawl_deadline = None;
                state.fire_crawl_deadline(deadline);
            }
            if let Some(preview) = state.preview.as_mut() {
                if preview.deadline.is_some_and(|at| now >= at) {
                    preview.deadline = None;
                    preview.read.dirty = true;
                }
            }
        }
        self.start_space_children_reads(now);
    }

    /// Stop every read and deadline. Rows stay for a reopen of the same space;
    /// the preview does not.
    pub(crate) fn cancel_space_children(&mut self) {
        self.space_children.abort_list();
        self.space_children.abort_preview();
        if let Some(state) = self.space_children.state.as_mut() {
            state.preview = None;
            state.more_wanted = false;
            state.crawl_deadline = None;
            state.filter_editing = false;
        }
    }

    fn start_space_children_reads(&mut self, now: Instant) {
        let Some(tx) = self.space_children.tx.clone() else {
            return;
        };
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        if state.read.may_start(now) {
            let kind = if state.read.dirty {
                Some(ListReadKind::Walk)
            } else if state.more_wanted && state.can_load_more() {
                Some(ListReadKind::More)
            } else {
                None
            };
            if let Some(kind) = kind {
                self.space_children.generation += 1;
                let generation = self.space_children.generation;
                state.read.begin(generation, now);
                state.loading = Some(kind);
                let target = state
                    .rows()
                    .len()
                    .clamp(SPACE_CHILDREN_PAGE_SIZE, MAX_LOADED_CHILDREN);
                let cursor = state.list.as_ref().and_then(|l| l.next_cursor.clone());
                let followed = match kind {
                    ListReadKind::More => state
                        .list
                        .as_ref()
                        .map(|l| l.followed.clone())
                        .unwrap_or_default(),
                    ListReadKind::Walk => HashSet::new(),
                };
                let (client, tx, key) = (self.client.clone(), tx.clone(), state.key.clone());
                let task = tokio::spawn(async move {
                    let result = match (kind, cursor) {
                        (ListReadKind::More, Some(cursor)) => {
                            next_children_page(&client, &key, &cursor, &followed).await
                        }
                        _ => walk_children(&client, &key, target).await,
                    };
                    let _ = tx.send(SpaceChildrenOutcome::List {
                        key,
                        generation,
                        kind,
                        result,
                    });
                });
                self.space_children.list_abort = Some(task.abort_handle());
            }
        }
        let Some(preview) = state.preview.as_mut() else {
            return;
        };
        if preview.read.dirty && preview.read.may_start(now) {
            self.space_children.generation += 1;
            let generation = self.space_children.generation;
            preview.read.begin(generation, now);
            let (client, key, room_id) = (
                self.client.clone(),
                state.key.clone(),
                preview.room_id.clone(),
            );
            let task = tokio::spawn(async move {
                let result = client
                    .room_discovery(key.account_id, &room_id)
                    .await
                    .map_err(ReadError::from);
                let _ = tx.send(SpaceChildrenOutcome::Preview {
                    key,
                    room_id,
                    generation,
                    result,
                });
            });
            self.space_children.preview_abort = Some(task.abort_handle());
        }
    }

    pub(crate) fn apply_space_children_outcome(&mut self, outcome: SpaceChildrenOutcome) {
        self.apply_space_children_outcome_at(outcome, Instant::now(), now_ms());
    }

    pub(crate) fn apply_space_children_outcome_at(
        &mut self,
        outcome: SpaceChildrenOutcome,
        now: Instant,
        now_ms: i64,
    ) {
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        match outcome {
            SpaceChildrenOutcome::List {
                key,
                generation,
                kind,
                result,
            } => {
                if state.key != key || state.read.request != Some(generation) {
                    return;
                }
                self.space_children.list_abort = None;
                state.loading = None;
                match result {
                    Ok(page) => {
                        state.read.succeed();
                        state.error = None;
                        state.arm_crawl_deadline(&page.crawl, now, now_ms);
                        match (kind, state.list.as_mut()) {
                            (ListReadKind::More, Some(list)) => {
                                let mut seen: HashSet<String> =
                                    list.rows.iter().map(|row| row.room_id.clone()).collect();
                                append_rows(&mut list.rows, &mut seen, page.rows);
                                if let Some(sent) = list.next_cursor.take() {
                                    list.followed.insert(sent);
                                }
                                list.next_cursor = page.next_cursor;
                                list.total = page.total;
                                list.crawl = page.crawl;
                                state.more_wanted = false;
                            }
                            _ => state.list = Some(page),
                        }
                        state.sync_selection(&self.rooms.rooms);
                    }
                    Err(error) if kind == ListReadKind::More && error.repeated_cursor => {
                        // Retrying would page in the same circle: stop
                        // offering more until the next walk replaces the
                        // list. Nothing is scheduled, so no "(retrying)".
                        state.read.request = None;
                        state.more_wanted = false;
                        if let Some(list) = state.list.as_mut() {
                            list.next_cursor = None;
                        }
                        state.error = Some(error);
                    }
                    Err(error) => {
                        state.read.fail(&error, now);
                        if kind == ListReadKind::Walk && !error.unsupported {
                            state.read.dirty = true;
                        }
                        if error.unsupported {
                            state.more_wanted = false;
                        }
                        state.error = Some(error);
                    }
                }
            }
            SpaceChildrenOutcome::Preview {
                key,
                room_id,
                generation,
                result,
            } => {
                let Some(preview) = state.preview.as_mut() else {
                    return;
                };
                if state.key != key
                    || preview.room_id != room_id
                    || preview.read.request != Some(generation)
                {
                    return;
                }
                self.space_children.preview_abort = None;
                match result {
                    Ok(value) => {
                        preview.read.succeed();
                        preview.error = None;
                        preview.deadline = summary_deadline(&value, now, now_ms);
                        preview.value = Some(value);
                    }
                    Err(error) => {
                        preview.read.fail(&error, now);
                        preview.read.dirty = !error.unsupported;
                        preview.error = Some(error);
                    }
                }
            }
        }
        if self.space_children_popup_is_open() {
            self.start_space_children_reads(now);
        }
    }

    /// `room_details.changed`: `space_hierarchy` for the open space re-reads
    /// the list; `discovery` for the previewed room re-reads the preview. A
    /// preview still waiting for an answer also re-reads on any
    /// `space_hierarchy` frame for the account, because a homeserver without
    /// room summaries fills the room from a crawl of some linking space.
    /// Notifications respect each read's failure backoff.
    pub(crate) fn note_space_children_details_changed(
        &mut self,
        key: &RoomKey,
        sources: &[RoomDetailSource],
        now: Instant,
    ) {
        self.note_space_children_details_changed_at(key, sources, now, now_ms());
    }

    pub(crate) fn note_space_children_details_changed_at(
        &mut self,
        key: &RoomKey,
        sources: &[RoomDetailSource],
        now: Instant,
        now_ms: i64,
    ) {
        if !self.space_children_popup_is_open() {
            return;
        }
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        if state.key.account_id != key.account_id {
            return;
        }
        let hierarchy = sources.contains(&RoomDetailSource::SpaceHierarchy);
        if hierarchy && state.key.room_id == key.room_id {
            state.read.dirty = true;
        }
        if let Some(preview) = state.preview.as_mut() {
            let named =
                sources.contains(&RoomDetailSource::Discovery) && preview.room_id == key.room_id;
            if named || (hierarchy && !preview_is_settled(preview, now_ms)) {
                preview.read.dirty = true;
            }
        }
        self.start_space_children_reads(now);
    }

    /// An `m.space.child` event in the open space changes its links. Crawl
    /// jobs are the only source of `space_hierarchy` frames.
    pub(crate) fn note_space_children_link_event(&mut self, key: &RoomKey, now: Instant) {
        if !self.space_children_popup_is_open() {
            return;
        }
        if let Some(state) = self
            .space_children
            .state
            .as_mut()
            .filter(|state| &state.key == key)
        {
            state.read.dirty = true;
        }
        self.start_space_children_reads(now);
    }

    /// Reconnect re-reads what the open popup shows. Each failing read may
    /// skip one backoff window.
    pub(crate) fn note_space_children_reconnect(&mut self, now: Instant) {
        if !self.space_children_popup_is_open() {
            return;
        }
        if let Some(state) = self.space_children.state.as_mut() {
            state.read.reconnect();
            if let Some(preview) = state.preview.as_mut() {
                preview.read.reconnect();
            }
        }
        self.start_space_children_reads(now);
    }

    /// Explicit refresh retries at once and starts the backoff over.
    pub(crate) fn refresh_space_children(&mut self, now: Instant) {
        if !self.space_children_popup_is_open() {
            return;
        }
        if let Some(state) = self.space_children.state.as_mut() {
            state.read.reset();
            if let Some(preview) = state.preview.as_mut() {
                preview.read.reset();
            }
        }
        self.start_space_children_reads(now);
    }

    /// Keys for the open popup. Returns false only for the close key in the
    /// list, so the shared popup handler closes it.
    ///
    /// The filter follows the `/whereami` member filter: the find shortcut
    /// opens the prompt, typing narrows the list, movement keys still move,
    /// Enter keeps the query and leaves the prompt, and Esc clears the query
    /// before it closes the popup. An empty prompt closes it at once.
    pub(crate) async fn handle_space_children_key(&mut self, key: KeyEvent) -> bool {
        let Some(state) = self.space_children.state.as_ref() else {
            return false;
        };
        let previewing = state.preview.is_some();
        let editing = state.filter_editing && !previewing;
        let filtered = !state.filter.is_empty();
        if editing {
            if self.shortcuts.submit.matches(key) {
                self.finish_child_filter_edit();
                return true;
            }
            if self.shortcuts.backspace.matches(key) {
                self.pop_child_filter_char();
                return true;
            }
            if !self.popup_scroll_key(key) {
                if let Some(ch) = popup_filter_text_char(key) {
                    // A letter bound to `find` is still typeable, as are
                    // AltGr characters (reported with Alt or Ctrl-Alt).
                    self.push_child_filter(std::iter::once(ch));
                    return true;
                }
            }
        } else if !previewing && self.shortcuts.find.matches(key) {
            if let Some(state) = self.space_children.state.as_mut() {
                state.filter_editing = true;
            }
            return true;
        }
        if self.shortcuts.clear_input.matches(key) {
            if previewing {
                self.space_children.abort_preview();
                if let Some(state) = self.space_children.state.as_mut() {
                    state.preview = None;
                }
                self.popup_scroll = 0;
                return true;
            }
            if filtered {
                self.clear_child_filter();
                return true;
            }
            return false;
        }
        if self.shortcuts.submit.matches(key) {
            if previewing {
                self.join_previewed_child().await;
            } else {
                self.open_selected_child().await;
            }
            return true;
        }
        let page = |up: bool| -> isize {
            if up {
                -8
            } else {
                8
            }
        };
        let delta = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => page(true),
            KeyCode::PageDown => page(false),
            _ if self.shortcuts.message_page_up.matches(key) => page(true),
            _ if self.shortcuts.message_page_down.matches(key) => page(false),
            _ => return true,
        };
        if previewing {
            self.popup_scroll = self.popup_scroll.saturating_add_signed(delta);
        } else {
            self.move_child_selection(delta);
        }
        true
    }

    /// Move among the children the filter keeps. Reaching the last of them
    /// loads the next page, and so does moving down when none match, so a
    /// filter can search past the first page.
    fn move_child_selection(&mut self, delta: isize) {
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        let visible = state.sync_selection(&self.rooms.rooms);
        let at_end = if visible.is_empty() {
            delta > 0
        } else {
            let rows = state.rows();
            let current = state
                .selected
                .as_ref()
                .and_then(|id| visible.iter().position(|&index| &rows[index].room_id == id))
                .unwrap_or(0);
            let next = current.saturating_add_signed(delta).min(visible.len() - 1);
            state.selected = Some(rows[visible[next]].room_id.clone());
            // Moving up onto the last row (a one-row list) is not paging on.
            delta > 0 && next + 1 == visible.len()
        };
        if at_end && state.can_load_more() {
            state.more_wanted = true;
            self.start_space_children_reads(Instant::now());
        }
    }

    /// The filter prompt is on screen: the list popup, not its preview.
    fn child_filter_prompt_is_live(&self) -> bool {
        self.space_children_popup_is_open()
            && self
                .space_children
                .state
                .as_ref()
                .is_some_and(|state| state.filter_editing && state.preview.is_none())
    }

    /// Stop taking keystrokes. The query stays, so the list stays narrowed.
    pub(crate) fn end_space_children_filter_prompt(&mut self) {
        if let Some(state) = self.space_children.state.as_mut() {
            state.filter_editing = false;
        }
    }

    /// The query changed: keep the selection on a match and show the list
    /// from the top, then the selection.
    fn child_filter_changed(&mut self) {
        if let Some(state) = self.space_children.state.as_mut() {
            state.sync_selection(&self.rooms.rooms);
        }
        self.popup_scroll = 0;
    }

    /// Append typed or pasted text, without control characters and up to
    /// the same cap as the `/whereami` member filter.
    fn push_child_filter(&mut self, chars: impl IntoIterator<Item = char>) {
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        let before = state.filter.len();
        let mut count = state.filter.chars().count();
        for ch in chars {
            if ch.is_control() {
                continue;
            }
            if count >= MEMBER_FILTER_MAX_CHARS {
                break;
            }
            state.filter.push(ch);
            count += 1;
        }
        if state.filter.len() != before {
            self.child_filter_changed();
        }
    }

    fn pop_child_filter_char(&mut self) {
        let popped = self
            .space_children
            .state
            .as_mut()
            .and_then(|state| state.filter.pop());
        if popped.is_some() {
            self.child_filter_changed();
        }
    }

    /// Paste into the filter while its prompt is open. Returns false when it
    /// is not, so the caller can try another buffer.
    pub(crate) fn paste_space_children_filter(&mut self, text: &str) -> bool {
        if !self.child_filter_prompt_is_live() {
            self.end_space_children_filter_prompt();
            return false;
        }
        self.push_child_filter(text.chars());
        true
    }

    /// Leave the prompt. A query that is only whitespace is cleared.
    fn finish_child_filter_edit(&mut self) {
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        state.filter_editing = false;
        if !state.filter.is_empty() && state.filter.trim().is_empty() {
            state.filter.clear();
            self.child_filter_changed();
        }
    }

    /// Drop the filter and show every loaded child again.
    fn clear_child_filter(&mut self) {
        if let Some(state) = self.space_children.state.as_mut() {
            state.filter.clear();
            state.filter_editing = false;
        }
        self.child_filter_changed();
    }

    /// The query to show in the title while the list is filtered or its
    /// prompt is open. `None` in the preview.
    pub(crate) fn space_children_filter(&self) -> Option<&str> {
        let state = self.space_children.state.as_ref()?;
        (state.preview.is_none() && (state.filter_editing || !state.filter.is_empty()))
            .then_some(state.filter.as_str())
    }

    /// The room list's index for a child this account has joined.
    fn joined_child_index(&self, account_id: Uuid, room_id: &str) -> Option<usize> {
        self.rooms
            .rooms
            .iter()
            .position(|room| room.account_id == account_id && room.room_id == room_id)
    }

    async fn open_selected_child(&mut self) {
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        state.sync_selection(&self.rooms.rooms);
        let account_id = state.key.account_id;
        let Some(row) = state
            .selected
            .as_ref()
            .and_then(|id| state.row(id))
            .cloned()
        else {
            let message = if state.folded_filter().is_some() {
                "no loaded child matches the filter"
            } else {
                "no child selected"
            };
            self.status = Status::Info(message.to_owned());
            return;
        };
        if let Some(index) = self.joined_child_index(account_id, &row.room_id) {
            if self.rooms.rooms[index].room_type.as_deref() == Some("m.space") {
                // A joined subspace is a sidebar header, not a timeline.
                self.open_space_children(RoomKey::from(&self.rooms.rooms[index]));
                return;
            }
            self.close_space_children();
            self.select_room_index(index).await;
            return;
        }
        if row.joined {
            self.status = Status::Info(
                "you have joined that room, but it is not in the room list yet".to_owned(),
            );
            return;
        }
        let Some(state) = self.space_children.state.as_mut() else {
            return;
        };
        let read = Read::pending();
        state.preview = Some(ChildPreview {
            room_id: row.room_id,
            read,
            value: None,
            error: None,
            deadline: None,
        });
        self.popup_scroll = 0;
        self.start_space_children_reads(Instant::now());
    }

    fn close_space_children(&mut self) {
        self.cancel_space_children();
        if self.space_children_popup_is_open() {
            self.mode = Mode::Compose;
        }
        self.popup_scroll = 0;
    }

    /// Join the previewed child through the `/join` flow: the space's
    /// account, the link's routing servers, and a Matrix link that keeps them
    /// if the join is retried from the composer.
    async fn join_previewed_child(&mut self) {
        let Some(state) = self.space_children.state.as_ref() else {
            return;
        };
        let Some(preview) = state.preview.as_ref() else {
            return;
        };
        let account_id = state.key.account_id;
        let room_id = preview.room_id.clone();
        if self.joined_child_index(account_id, &room_id).is_some() {
            self.open_selected_child().await;
            return;
        }
        let via = state
            .row(&room_id)
            .map(|row| join_via(&row.via))
            .unwrap_or_default();
        let title = child_title(&self.rooms.rooms, account_id, state.row(&room_id), preview);
        let join_source = ruma::RoomId::parse(&room_id)
            .map(|id| {
                let servers = via
                    .iter()
                    .filter_map(|server| ruma::ServerName::parse(server).ok())
                    .collect::<Vec<_>>();
                id.matrix_to_uri_via(servers).to_string()
            })
            .unwrap_or_else(|_| room_id.clone());
        self.request_or_perform_room_action(PendingRoomAction {
            kind: RoomActionKind::Join,
            key: RoomKey {
                account_id,
                room_id,
            },
            room_title: title,
            user_id: None,
            reason: None,
            server_names: via,
            join_source,
        });
        if !self.space_children_popup_is_open() {
            self.cancel_space_children();
        }
    }

    pub(crate) fn space_children_title(&self) -> String {
        let submit = self.shortcuts.submit.label();
        let close = self.shortcuts.clear_input.label();
        match self
            .space_children
            .state
            .as_ref()
            .and_then(|state| state.preview.as_ref())
        {
            Some(_) => format!("Room preview  ({submit} join, {close} back)"),
            None => format!(
                "Space  ({} filter, {submit} open or preview, {close} close)",
                self.shortcuts.find.label()
            ),
        }
    }

    /// The popup body, wrapped to `width`, and the selected row's range so
    /// the caller can scroll it into view. Reads the wall clock for the
    /// staleness labels.
    pub(crate) fn space_children_lines(
        &self,
        width: usize,
    ) -> (Vec<Line<'static>>, Option<Range<usize>>) {
        self.space_children_lines_at(width, now_ms())
    }

    pub(crate) fn space_children_lines_at(
        &self,
        width: usize,
        now_ms: i64,
    ) -> (Vec<Line<'static>>, Option<Range<usize>>) {
        let Some(state) = self.space_children.state.as_ref() else {
            return (vec![Line::from("No space selected.")], None);
        };
        let time_format = self.display.time_format;
        let width = width.max(1);
        let wrap = |lines: Vec<String>, colors: &ColorScheme| -> Vec<Line<'static>> {
            lines
                .into_iter()
                .flat_map(|line| wrap_styled_line(styled_line(line, colors), width))
                .collect()
        };
        if let Some(preview) = state.preview.as_ref() {
            let lines = preview_lines(self, state, preview, time_format, now_ms);
            return (wrap(lines, &self.colors), None);
        }
        let rows = state.rows();
        let joined = joined_rooms(&self.rooms.rooms, state.key.account_id);
        let visible = state.visible_in(&joined);
        let matches = state.folded_filter().map(|_| visible.len());
        let mut lines = wrap(
            header_lines(self, state, matches, time_format, now_ms),
            &self.colors,
        );
        if state.list.is_some() && rows.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from("This space has no children."));
            return (lines, None);
        }
        if !rows.is_empty() {
            lines.push(Line::from(""));
        }
        if matches == Some(0) {
            let mut note = vec!["No loaded child matches.".to_owned()];
            if state.loading == Some(ListReadKind::More) {
                note.push("Loading more children…".to_owned());
            } else if state.can_load_more() {
                note.push("Press Down to load more children.".to_owned());
            }
            lines.extend(wrap(note, &self.colors));
            return (lines, None);
        }
        let selected_id = state
            .selected
            .clone()
            .filter(|id| visible.iter().any(|&index| &rows[index].room_id == id))
            .or_else(|| visible.first().map(|&index| rows[index].room_id.clone()));
        let crawl_active = state
            .list
            .as_ref()
            .is_some_and(|list| crawl_is_active(&list.crawl));
        let mut selected_range = None;
        for row in visible.iter().map(|&index| &rows[index]) {
            let selected = selected_id.as_deref() == Some(row.room_id.as_str());
            let start = lines.len();
            let spans = child_row_spans(
                self,
                joined.get(row.room_id.as_str()).copied(),
                row,
                selected,
                crawl_active,
                time_format,
                now_ms,
            );
            for spans in rich_lines_to_spans(wrap_rich_lines(spans, width, width)) {
                lines.push(Line::from(spans));
            }
            if selected {
                selected_range = Some(start..lines.len());
            }
        }
        (lines, selected_range)
    }

    pub(crate) fn reveal_selected_child(&mut self, range: Option<Range<usize>>, page_size: usize) {
        let Some(range) = range else {
            return;
        };
        if range.start < self.popup_scroll {
            self.popup_scroll = range.start;
        } else if range.end > self.popup_scroll.saturating_add(page_size) {
            self.popup_scroll = range.end.saturating_sub(page_size);
        }
    }
}

/// Server-supplied text: drop bidi controls so a name cannot reorder the
/// rest of the row. `styled_line` replaces other control characters.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !super::is_bidi_control(*ch))
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn nonblank(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.trim().is_empty())
}

fn available(discovered: Option<&DiscoveredRoomDto>) -> Option<&DiscoveredRoomDto> {
    discovered.filter(|d| d.status == DiscoveryStatus::Available)
}

/// A child's title: the room list's when the account has joined it (synced
/// state is authoritative), otherwise the discovered name or alias, then the
/// child's synced name, then its room ID. `listed` is the account's room-list
/// entry for the child, if any.
fn row_title(listed: Option<&RoomDto>, row: &SpaceChildRow) -> String {
    if let Some(room) = listed {
        return clean(room.title());
    }
    let discovered = available(row.discovered.as_ref()).filter(|_| !row.joined);
    let title = discovered
        .and_then(|d| nonblank(d.name.as_deref()).or(nonblank(d.canonical_alias.as_deref())))
        .or(nonblank(row.name.as_deref()))
        .unwrap_or(&row.room_id);
    clean(title)
}

/// The preview's title, preferring `/discovery` over the list row.
fn child_title(
    rooms: &[RoomDto],
    account_id: Uuid,
    row: Option<&SpaceChildRow>,
    preview: &ChildPreview,
) -> String {
    let discovered = available(
        preview
            .value
            .as_ref()
            .and_then(|value| value.discovered.as_ref()),
    );
    if let Some(title) = discovered
        .and_then(|d| nonblank(d.name.as_deref()).or(nonblank(d.canonical_alias.as_deref())))
    {
        return clean(title);
    }
    match row {
        Some(row) => row_title(
            rooms
                .iter()
                .find(|room| room.account_id == account_id && room.room_id == row.room_id),
            row,
        ),
        None => clean(&preview.room_id),
    }
}

fn crawl_is_active(crawl: &SpaceDiscoveryDto) -> bool {
    matches!(
        crawl.state,
        DetailRefreshState::Queued | DetailRefreshState::Running
    )
}

fn join_rule_label(rule: &str) -> String {
    match rule {
        "public" => "anyone can join".to_owned(),
        "invite" => "invite only".to_owned(),
        "knock" => "ask to join".to_owned(),
        "restricted" => "members of another room can join".to_owned(),
        "knock_restricted" => "ask to join, or members of another room can join".to_owned(),
        "private" => "private".to_owned(),
        other => format!("join rule {}", clean(other)),
    }
}

fn crawl_failure_label(failure: &str) -> &'static str {
    match failure {
        "timeout" => "timed out",
        "server_error" => "server error",
        "rate_limited" => "rate limited",
        "transport" => "connection failed",
        "unauthorized" => "authentication failed",
        "invalid_response" => "invalid response",
        "forbidden" => "your homeserver refused to list this space",
        "not_found" => "your homeserver does not know this space",
        "too_large" => "one room's entry was too large",
        "pagination_loop" => "your homeserver repeated a page",
        "cursor_expired" => "the listing expired twice",
        _ => "unrecognized error",
    }
}

/// The space-directory crawl, in one line.
fn crawl_line(crawl: &SpaceDiscoveryDto, time_format: TimeFormat, now_ms: i64) -> String {
    let rooms = |count: i64| match count {
        1 => "1 room".to_owned(),
        n => format!("{n} rooms"),
    };
    let mut line = match (crawl.support, crawl.outcome) {
        (DiscoverySupport::Unsupported, _) => {
            "unavailable (your homeserver does not support it)".to_owned()
        }
        (_, None) => match crawl.state {
            DetailRefreshState::Queued => "queued".to_owned(),
            DetailRefreshState::Running => "reading…".to_owned(),
            _ => "not read yet".to_owned(),
        },
        (_, Some(CrawlOutcome::InProgress)) => format!(
            "reading ({} so far, {} read)",
            rooms(crawl.rooms_cached),
            match crawl.pages {
                1 => "1 page".to_owned(),
                n => format!("{n} pages"),
            }
        ),
        (_, Some(CrawlOutcome::Complete)) => {
            let mut text = format!("complete ({})", rooms(crawl.rooms_cached));
            if let Some(at) = crawl.completed_at {
                text.push_str(&format!(", updated {}", format_datetime(at, time_format)));
            }
            text
        }
        (_, Some(CrawlOutcome::Truncated)) => {
            let reason = crawl
                .failure
                .as_deref()
                .map_or("page limit reached", crawl_failure_label);
            format!(
                "stopped early ({reason}; {} listed)",
                rooms(crawl.rooms_cached)
            )
        }
        (_, Some(CrawlOutcome::Failed)) => {
            let reason = crawl
                .failure
                .as_deref()
                .map_or("unrecognized error", crawl_failure_label);
            format!(
                "unavailable (failed: {reason}; {} so far)",
                rooms(crawl.rooms_cached)
            )
        }
        (_, Some(CrawlOutcome::Unrecognized)) => "unavailable (unrecognized status)".to_owned(),
    };
    let ended = matches!(
        crawl.outcome,
        Some(CrawlOutcome::Complete | CrawlOutcome::Truncated)
    );
    if ended && crawl.expires_at.is_some_and(|at| at <= now_ms) {
        line.push_str(" (may be out of date)");
    }
    // An ended crawl that is running again is refreshing; a crawl still in
    // progress already says it is reading.
    if crawl.outcome.is_some() && crawl.outcome != Some(CrawlOutcome::InProgress) {
        match crawl.state {
            DetailRefreshState::Queued => line.push_str(" (refresh queued)"),
            DetailRefreshState::Running => line.push_str(" (refreshing…)"),
            _ => {}
        }
    }
    if let Some(at) = crawl.next_attempt_at.filter(|at| *at > now_ms) {
        line.push_str(&format!(
            " (retry no earlier than {})",
            format_datetime(at, time_format)
        ));
    }
    line
}

fn read_error_phrase(error: &ReadError) -> String {
    if error.unsupported {
        "unavailable (this axon server does not provide it)".to_owned()
    } else {
        format!("unavailable (request failed: {})", clean(&error.message))
    }
}

/// The lines above the list. `matches` is how many loaded children the
/// filter keeps, or `None` without a filter.
fn header_lines(
    app: &App,
    state: &SpaceChildrenState,
    matches: Option<usize>,
    time_format: TimeFormat,
    now_ms: i64,
) -> Vec<String> {
    let space = app.joined_space_room(&state.key);
    let mut lines = vec![format!(
        "Space: {}",
        space.map_or_else(|| clean(&state.key.room_id), |room| clean(room.title()))
    )];
    if app.accounts.accounts.len() > 1 {
        if let Some(user) = space.and_then(|room| room.account_user_id.as_deref()) {
            lines.push(format!("Account: {}", clean(user)));
        }
    }
    let loading = state.loading;
    let children = match (&state.list, &state.error) {
        (Some(list), _) => {
            let shown = list.rows.len();
            let mut text = if list.next_cursor.is_none() && shown as u64 >= list.total {
                format!("{shown}")
            } else {
                format!("showing {shown} of {}", list.total.max(shown as u64))
            };
            if loading == Some(ListReadKind::More) {
                text.push_str(" (loading more…)");
            } else if list.next_cursor.is_some() {
                if shown >= MAX_LOADED_CHILDREN {
                    text.push_str(&format!(" (this list loads at most {MAX_LOADED_CHILDREN})"));
                } else {
                    text.push_str(" (more load at the end of the list)");
                }
            }
            text
        }
        (None, Some(error)) => read_error_phrase(error),
        (None, None) if loading.is_some() => "loading…".to_owned(),
        (None, None) => "not loaded".to_owned(),
    };
    lines.push(format!("Children: {children}"));
    if let Some(matches) = matches {
        lines.push(format!(
            "Filter: {matches} of {} loaded children match",
            state.rows().len()
        ));
    }
    if let Some(list) = &state.list {
        lines.push(format!(
            "Space directory: {}",
            crawl_line(&list.crawl, time_format, now_ms)
        ));
        if let Some(error) = &state.error {
            let mut line = format!(
                "Refresh: {}; showing the last answer",
                read_error_phrase(error)
            );
            if state.read.retry_at.is_some() {
                line.push_str(" (retrying)");
            }
            lines.push(line);
        } else if loading == Some(ListReadKind::Walk) {
            lines.push("Refresh: loading…".to_owned());
        }
    }
    lines
}

fn age_note(discovered: &DiscoveredRoomDto, time_format: TimeFormat, now_ms: i64) -> String {
    let source = match discovered.source {
        DiscoverySource::Hierarchy => "space directory",
        DiscoverySource::Summary => "room summary",
        DiscoverySource::Unrecognized => "your homeserver",
    };
    let mut note = format!(
        "from the {source}, updated {}",
        format_datetime(discovered.observed_at, time_format)
    );
    if discovered.expires_at <= now_ms {
        note.push_str(" (may be out of date)");
    }
    note
}

fn status_phrase(status: DiscoveryStatus) -> &'static str {
    match status {
        DiscoveryStatus::Available => "available",
        DiscoveryStatus::NotReturned => {
            "not in the space directory any more (you may have lost access)"
        }
        DiscoveryStatus::Forbidden => "your homeserver refused a summary of this room",
        DiscoveryStatus::NotFound => "your homeserver does not know this room",
        DiscoveryStatus::Unrecognized => "unrecognized space-directory status",
    }
}

fn child_row_spans(
    app: &App,
    listed: Option<&RoomDto>,
    row: &SpaceChildRow,
    selected: bool,
    crawl_active: bool,
    time_format: TimeFormat,
    now_ms: i64,
) -> Vec<Vec<RichSpan>> {
    let hint = Style::default().fg(app.colors.input_hint);
    let title_style = if selected {
        Style::default()
            .fg(app.colors.selected_room)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let joined = row.joined || listed.is_some();
    let room_type = match listed {
        Some(room) => room.room_type.as_deref(),
        None if joined => row.room_type.as_deref(),
        None => available(row.discovered.as_ref())
            .and_then(|d| d.room_type.as_deref())
            .or(row.room_type.as_deref()),
    };
    let mut title = vec![
        RichSpan::new(if selected { "> " } else { "  " }, Style::default()),
        RichSpan::new(row_title(listed, row), title_style),
    ];
    if room_type == Some("m.space") {
        title.push(RichSpan::new(" [space]", Style::default()));
    }
    if row.suggested {
        title.push(RichSpan::new(" (suggested)", Style::default()));
    }
    let detail = if joined {
        vec![RichSpan::new("joined", Style::default())]
    } else {
        match row.discovered.as_ref() {
            Some(discovered) if discovered.status == DiscoveryStatus::Available => {
                let mut parts = vec!["not joined".to_owned()];
                if let Some(rule) = discovered.join_rule.as_deref() {
                    parts.push(join_rule_label(rule));
                }
                if let Some(count) = discovered.num_joined_members {
                    parts.push(match count {
                        1 => "1 member".to_owned(),
                        n => format!("{n} members"),
                    });
                }
                parts.push(age_note(discovered, time_format, now_ms));
                vec![RichSpan::new(parts.join(" · "), Style::default())]
            }
            Some(discovered) => vec![
                RichSpan::new("not joined · ", Style::default()),
                RichSpan::new(status_phrase(discovered.status), hint),
            ],
            None if crawl_active => vec![
                RichSpan::new("not joined · ", Style::default()),
                RichSpan::new("reading the space directory…", hint),
            ],
            None => vec![
                RichSpan::new("not joined · ", Style::default()),
                RichSpan::new("not in the space directory yet", hint),
            ],
        }
    };
    let mut detail_line = vec![RichSpan::gutter("    ", Style::default())];
    detail_line.extend(detail);
    vec![title, detail_line]
}

fn yes_no(value: Option<bool>, yes: &str, no: &str) -> String {
    match value {
        Some(true) => yes.to_owned(),
        Some(false) => no.to_owned(),
        None => "unknown (not reported)".to_owned(),
    }
}

fn preview_lines(
    app: &App,
    state: &SpaceChildrenState,
    preview: &ChildPreview,
    time_format: TimeFormat,
    now_ms: i64,
) -> Vec<String> {
    let account_id = state.key.account_id;
    let row = state.row(&preview.room_id);
    let value = preview.value.as_ref();
    // `/discovery` is the selected room's read. Until it answers, the list
    // row's copy of the same discovery row stands in.
    let discovered = match value {
        Some(value) => value.discovered.as_ref(),
        None => row.and_then(|row| row.discovered.as_ref()),
    };
    let mut lines = vec![
        format!(
            "Name: {}",
            child_title(&app.rooms.rooms, account_id, row, preview)
        ),
        format!("Matrix ID: {}", clean(&preview.room_id)),
    ];
    if let Some(space) = app.joined_space_room(&state.key) {
        lines.push(format!("Space: {}", clean(space.title())));
    }
    lines.push("Membership: not joined".to_owned());
    match discovered {
        Some(d) if d.status == DiscoveryStatus::Available => {
            lines.push(format!("Source: {}", age_note(d, time_format, now_ms)));
            let text = |value: Option<&str>| {
                value.map_or_else(|| "unknown (not reported)".to_owned(), clean)
            };
            lines.push(format!(
                "Canonical alias: {}",
                text(d.canonical_alias.as_deref())
            ));
            lines.push(format!("Topic: {}", text(d.topic.as_deref())));
            lines.push(format!(
                "Members: {}",
                d.num_joined_members.map_or_else(
                    || "unknown (not reported)".to_owned(),
                    |n| format!("{n} joined")
                )
            ));
            lines.push(format!(
                "Join rule: {}",
                d.join_rule
                    .as_deref()
                    .map_or_else(|| "unknown (not reported)".to_owned(), join_rule_label)
            ));
            lines.push(format!(
                "Type: {}",
                match d.room_type.as_deref() {
                    Some("m.space") => "space".to_owned(),
                    Some(other) => clean(other),
                    None => "room".to_owned(),
                }
            ));
            lines.push(format!(
                "Encryption: {}",
                d.encryption.as_deref().map_or_else(
                    || "unknown (your homeserver did not report it)".to_owned(),
                    clean
                )
            ));
            lines.push(format!("Room version: {}", text(d.room_version.as_deref())));
            lines.push(format!(
                "Readable before joining: {}",
                yes_no(d.world_readable, "yes", "no")
            ));
            lines.push(format!(
                "Guest access: {}",
                yes_no(d.guest_can_join, "guests can join", "guests cannot join")
            ));
            if !d.withheld.is_empty() {
                let fields: Vec<String> = d.withheld.iter().map(|f| clean(f)).collect();
                lines.push(format!("Withheld: {} (malformed)", fields.join(", ")));
            }
        }
        Some(d) => lines.push(format!(
            "Summary: {} ({})",
            status_phrase(d.status),
            age_note(d, time_format, now_ms)
        )),
        None => {}
    }
    lines.push(summary_status_line(
        preview,
        discovered.is_some(),
        time_format,
        now_ms,
    ));
    if let Some(row) = row {
        let via = join_via(&row.via);
        let account = app
            .joined_space_room(&state.key)
            .and_then(|room| room.account_user_id.as_deref())
            .filter(|_| app.accounts.accounts.len() > 1)
            .map(clean);
        let mut line = "Join: through ".to_owned();
        line.push_str(&match via.as_slice() {
            [] => "your homeserver".to_owned(),
            servers => servers.join(", "),
        });
        if let Some(account) = account {
            line.push_str(&format!(" as {account}"));
        }
        lines.push("".to_owned());
        lines.push(line);
    }
    lines
}

/// Where the room-summary read stands, never implying a missing summary
/// means the room has no such details.
fn summary_status_line(
    preview: &ChildPreview,
    has_answer: bool,
    time_format: TimeFormat,
    now_ms: i64,
) -> String {
    if let Some(error) = &preview.error {
        let mut line = format!("Summary: {}", read_error_phrase(error));
        if has_answer {
            line.push_str("; showing the last answer");
        }
        return line;
    }
    let Some(value) = preview.value.as_ref() else {
        return "Summary: loading…".to_owned();
    };
    let mut line = if !value.eligible {
        "Summary: unavailable (no space you have joined links this room now)".to_owned()
    } else if value.support == DiscoverySupport::Unsupported {
        "Summary: room summaries are not supported by your homeserver; the space directory fills this in"
            .to_owned()
    } else if has_answer {
        "Summary: current".to_owned()
    } else {
        match value.refresh.state {
            DetailRefreshState::Idle => "Summary: unknown (not looked up yet)".to_owned(),
            _ => "Summary: waiting for your homeserver".to_owned(),
        }
    };
    line.push_str(&refresh_note(&value.refresh));
    if let Some(at) = value.refresh.next_attempt_at.filter(|at| *at > now_ms) {
        line.push_str(&format!(
            " (retry no earlier than {})",
            format_datetime(at, time_format)
        ));
    }
    line
}

#[cfg(test)]
mod tests;
