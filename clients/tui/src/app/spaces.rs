//! Shallow space projection and instance order (ADR 0103).
//! The main loop owns every map. Workers return keyed, versioned outcomes;
//! neither key handling nor the renderer waits for network work.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Semaphore};
use tokio::task::AbortHandle;

use super::image_packs::is_pack_room;
use super::{App, BootstrapStage, RoomFilter, RoomKey, Status};
use crate::api::{
    hierarchy_limit_message, ApiError, EventDto, HierarchyLimit, HierarchyReadError, MemberDto,
    PreferenceDto, PreferencesChangedDto, RoomDto, TimelinePage, HIERARCHY_PAGE_SIZE,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

const WORKERS: usize = 4;
const LOOKAHEAD: usize = 8;
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
// Local hierarchy pages, not homeserver discovery pages (ADR 0135).
const HIERARCHY_MAX_PAGES: usize = 200;
const HIERARCHY_MAX_BYTES: usize = 16 * 1024 * 1024;
const HIERARCHY_TIMEOUT: Duration = Duration::from_secs(60);
const HIERARCHY_CURSOR_BYTES: usize = 4096;
const HIERARCHY_PAGE_LIMIT_ERROR: &str = "space hierarchy exceeds 200 pages";
const HIERARCHY_DEADLINE_ERROR: &str = "space hierarchy exceeded 60-second walk deadline";
/// Transient walk failures, including the 60-second walk deadline, wait 30s,
/// then 60s, 120s, and 240s, matching room-info reads.
/// A byte-total, per-page size, or page-count failure starts at that cap:
/// another full walk cannot succeed until the space shrinks, and each attempt
/// can transfer 16 MiB and hold one of the four workers for 60s.
const HIERARCHY_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const HIERARCHY_MAX_FAILURES: u32 = 4;

/// A local limit the same space will hit again until it shrinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetKind {
    TotalBytes,
    PageBytes,
    Pages,
}

/// Why a hierarchy walk stopped before a complete grouping.
#[derive(Debug)]
pub(crate) enum WalkFailure {
    Budget(BudgetKind),
    /// A timeout, transport error, invalid page, or the 60-second deadline.
    /// A slow link can clear on the next attempt, so these stay on the ladder.
    Transient(ApiError),
}

impl From<HierarchyReadError> for WalkFailure {
    fn from(err: HierarchyReadError) -> Self {
        match err {
            HierarchyReadError::Limit(HierarchyLimit::TotalBytes) => {
                Self::Budget(BudgetKind::TotalBytes)
            }
            HierarchyReadError::Limit(HierarchyLimit::PageBytes) => {
                Self::Budget(BudgetKind::PageBytes)
            }
            HierarchyReadError::Other(err) => Self::Transient(err),
        }
    }
}

impl fmt::Display for WalkFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Budget(BudgetKind::TotalBytes) => {
                f.write_str(hierarchy_limit_message(HierarchyLimit::TotalBytes))
            }
            Self::Budget(BudgetKind::PageBytes) => {
                f.write_str(hierarchy_limit_message(HierarchyLimit::PageBytes))
            }
            Self::Budget(BudgetKind::Pages) => f.write_str(HIERARCHY_PAGE_LIMIT_ERROR),
            Self::Transient(err) => write!(f, "{err}"),
        }
    }
}

/// Publish membership atomically only after the last page. An interrupted walk
/// cannot prove absence, so it must never prune the last complete grouping.
async fn walk_space_children(
    client: &crate::api::AxonClient,
    key: &RoomKey,
) -> Result<Vec<String>, WalkFailure> {
    tokio::time::timeout(HIERARCHY_TIMEOUT, async {
        let mut children = Vec::new();
        let mut seen = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor = None;
        let mut remaining_bytes = HIERARCHY_MAX_BYTES;
        for _ in 0..HIERARCHY_MAX_PAGES {
            let (page, bytes) = client
                .space_hierarchy(
                    key.account_id,
                    &key.room_id,
                    cursor.as_deref(),
                    remaining_bytes,
                )
                .await?;
            remaining_bytes -= bytes;
            if page.room_id != key.room_id || page.children.len() > HIERARCHY_PAGE_SIZE {
                return Err(WalkFailure::Transient(ApiError::Request(
                    "invalid space hierarchy page".to_owned(),
                )));
            }
            for child in page.children {
                if child.parent_room_id != key.room_id
                    || ruma::RoomId::parse(&child.room_id).is_err()
                    || child.via.is_empty()
                    || child.via.iter().any(String::is_empty)
                {
                    return Err(WalkFailure::Transient(ApiError::Request(
                        "invalid space hierarchy child".to_owned(),
                    )));
                }
                if seen.insert(child.room_id.clone()) {
                    children.push(child.room_id);
                }
            }
            let Some(next) = page.next_cursor else {
                // A moving hierarchy can grow during pagination. Do not claim
                // completeness when the last snapshot still names more links.
                if (children.len() as u64) < page.total_children {
                    return Err(WalkFailure::Transient(ApiError::Request(
                        "space hierarchy ended before its total".to_owned(),
                    )));
                }
                return Ok(children);
            };
            if next.is_empty()
                || next.len() > HIERARCHY_CURSOR_BYTES
                || next.chars().any(|c| c.is_whitespace() || c.is_control())
                || !cursors.insert(next.clone())
            {
                return Err(WalkFailure::Transient(ApiError::Request(
                    "invalid or repeated space hierarchy cursor".to_owned(),
                )));
            }
            cursor = Some(next);
        }
        Err(WalkFailure::Budget(BudgetKind::Pages))
    })
    .await
    .map_err(|_| WalkFailure::Transient(ApiError::Request(HIERARCHY_DEADLINE_ERROR.to_owned())))?
}

fn hierarchy_retry_delay(failures: u32) -> Duration {
    let steps = failures.saturating_sub(1).min(HIERARCHY_MAX_FAILURES - 1);
    HIERARCHY_RETRY_INTERVAL * (1_u32 << steps)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SidebarRow {
    Space {
        index: usize,
        expanded: bool,
    },
    Room {
        index: usize,
        indented: bool,
        number: usize,
    },
    Ungrouped {
        provisional: bool,
    },
    Divider,
}

impl SidebarRow {
    pub(crate) fn index(&self) -> Option<usize> {
        match self {
            Self::Space { index, .. } | Self::Room { index, .. } => Some(*index),
            _ => None,
        }
    }

    pub(crate) fn height(&self, wide: bool) -> usize {
        if !wide && matches!(self, Self::Room { .. }) {
            2
        } else {
            1
        }
    }
}

/// The section containing the first visible child or divider. A section
/// heading already in the viewport does not need another copy above it.
pub(crate) fn sidebar_section_header(rows: &[SidebarRow], start: usize) -> Option<usize> {
    if !matches!(
        rows.get(start),
        Some(SidebarRow::Room { .. } | SidebarRow::Divider)
    ) {
        return None;
    }
    rows[..start]
        .iter()
        .rposition(|row| matches!(row, SidebarRow::Space { .. } | SidebarRow::Ungrouped { .. }))
}

#[derive(Default)]
pub(crate) struct ChildrenState {
    pub(crate) children: Option<Vec<String>>,
    pub(crate) error: Option<String>,
    dirty: bool,
    inflight: Option<u64>,
    abort: Option<AbortHandle>,
    retry_at: Option<Instant>,
    /// Consecutive failed walks since the last complete one.
    /// Cancellation and stale results leave it unchanged.
    failures: u32,
    /// A relationship changed while a capped walk was already in flight.
    /// That walk is left running. Success schedules one follow-up; failure does not.
    follow_up: bool,
}

impl ChildrenState {
    fn invalidate(&mut self) {
        self.dirty = true;
        self.inflight = None;
        self.follow_up = false;
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.children.is_none() || self.dirty || self.inflight.is_some()
    }
}

pub(crate) struct SpacesState {
    /// A header can have focus while `rooms.selected` keeps the open timeline.
    pub(crate) focus: Option<RoomKey>,
    pub(crate) collapsed: HashSet<RoomKey>,
    /// Explicit expansion choices made while a filter is revealing matches.
    pub(crate) filter_expanded: HashMap<RoomKey, bool>,
    pub(crate) children: HashMap<RoomKey, ChildrenState>,
    pub(crate) order: Vec<RoomKey>,
    pub(crate) order_error: Option<String>,
    pub(crate) tx: Option<mpsc::UnboundedSender<SpaceOutcome>>,
    workers: Arc<Semaphore>,
    next_request: u64,
    timeline: Option<PendingTimeline>,
    order_ready: bool,
    order_revision: u64,
    order_dirty: bool,
    order_inflight: bool,
    order_read_again: bool,
    order_retry_at: Option<Instant>,
    order_failures: u32,
    launch_deadline: Option<Instant>,
    launch_started: bool,
    navigation: Option<SpaceNavigation>,
    reconnect_refresh_at: Option<Instant>,
}

impl Default for SpacesState {
    fn default() -> Self {
        Self {
            focus: None,
            collapsed: HashSet::new(),
            filter_expanded: HashMap::new(),
            children: HashMap::new(),
            order: Vec::new(),
            order_error: None,
            tx: None,
            workers: Arc::new(Semaphore::new(WORKERS)),
            next_request: 0,
            timeline: None,
            order_ready: false,
            order_revision: 0,
            order_dirty: false,
            order_inflight: false,
            order_read_again: true,
            order_retry_at: None,
            order_failures: 0,
            launch_deadline: None,
            launch_started: false,
            navigation: None,
            reconnect_refresh_at: None,
        }
    }
}

enum LaunchSelection {
    Waiting(Option<RoomKey>),
    Ready(Option<usize>),
}

#[derive(Clone)]
struct SpaceNavigation {
    key: RoomKey,
    advance_if_empty: bool,
}

struct PendingTimeline {
    request: u64,
    key: RoomKey,
    abort: AbortHandle,
    live: Vec<EventDto>,
    overflow: bool,
}

pub(crate) struct SidebarTimelineOutcome {
    room: RoomDto,
    request: u64,
    page: Result<TimelinePage, ApiError>,
    members: Result<Vec<MemberDto>, ApiError>,
}

pub(crate) enum SpaceOutcome {
    Timeline(Box<SidebarTimelineOutcome>),
    Children {
        key: RoomKey,
        request: u64,
        result: Result<Vec<String>, WalkFailure>,
    },
    OrderRead {
        revision: u64,
        result: Result<PreferenceDto, ApiError>,
    },
    OrderWrite {
        revision: u64,
        result: Result<(), ApiError>,
    },
}

impl RoomKey {
    pub(crate) fn preference_entry(&self) -> String {
        format!("{}/{}", self.account_id, self.room_id)
    }
}

fn parse_order(value: serde_json::Value) -> Result<Vec<RoomKey>, String> {
    if serde_json::to_vec(&value)
        .map_err(|_| "invalid space order")?
        .len()
        > 64 * 1024
    {
        return Err("space order exceeds 64 KiB".to_owned());
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Order {
        spaces: Vec<String>,
    }
    let parsed: Order =
        serde_json::from_value(value).map_err(|_| "invalid space order".to_owned())?;
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    for entry in parsed.spaces {
        let (account, room_id) = entry.split_once('/').ok_or("invalid space order key")?;
        let account_id =
            uuid::Uuid::parse_str(account).map_err(|_| "invalid space order account")?;
        if !room_id.starts_with('!') || room_id.len() <= 1 {
            return Err("invalid space order room".to_owned());
        }
        let key = RoomKey {
            account_id,
            room_id: room_id.to_owned(),
        };
        if seen.insert(key.clone()) {
            keys.push(key);
        }
    }
    Ok(keys)
}

impl App {
    pub(crate) fn space_launch_pending(&self) -> bool {
        self.spaces.launch_deadline.is_some()
    }

    pub(crate) fn begin_space_launch(&mut self) {
        if self.spaces.launch_started || !self.space_tree_enabled() {
            return;
        }
        self.spaces.launch_started = true;
        self.spaces.launch_deadline = Some(Instant::now() + LAUNCH_TIMEOUT);
        self.rooms.selected = None;
        self.rooms.scroll = 0;
        self.spaces.focus = self
            .ordered_space_indices(self.active_account_filter())
            .first()
            .map(|&index| RoomKey::from(&self.rooms.rooms[index]));
    }

    fn launch_selection(&self) -> LaunchSelection {
        if self
            .eligible_room_indices(self.active_account_filter())
            .is_empty()
        {
            return LaunchSelection::Ready(None);
        }
        if self.space_tree_enabled()
            && !self.spaces.order_ready
            && self.spaces.order_error.is_none()
        {
            return LaunchSelection::Waiting(None);
        }
        for row in self.sidebar_rows(self.active_account_filter()) {
            match row {
                SidebarRow::Space { index, .. } => {
                    let key = RoomKey::from(&self.rooms.rooms[index]);
                    if self
                        .spaces
                        .children
                        .get(&key)
                        .is_none_or(|state| state.children.is_none() && state.error.is_none())
                    {
                        return LaunchSelection::Waiting(Some(key));
                    }
                }
                SidebarRow::Room { index, .. } => return LaunchSelection::Ready(Some(index)),
                _ => {}
            }
        }
        LaunchSelection::Ready(None)
    }

    fn cancel_space_launch(&mut self) {
        self.spaces.launch_started = true;
        self.spaces.launch_deadline = None;
        if self.bootstrap == BootstrapStage::Spaces {
            self.note_stage_elapsed("space selection");
            self.bootstrap = BootstrapStage::Done;
        }
    }

    pub(crate) fn finish_space_launch(&mut self, now: Instant) {
        if self.bootstrap != BootstrapStage::Spaces {
            return;
        }
        let Some(deadline) = self.spaces.launch_deadline else {
            return;
        };
        let index = match self.launch_selection() {
            LaunchSelection::Ready(index) => index,
            LaunchSelection::Waiting(_) if now >= deadline => {
                self.visible_room_indices().first().copied()
            }
            LaunchSelection::Waiting(_) => return,
        };
        self.cancel_space_launch();
        if let Some(index) = index {
            self.activate_sidebar_room(index);
        }
    }

    pub(crate) fn ordered_space_indices(&self, account: Option<uuid::Uuid>) -> Vec<usize> {
        let ranks: HashMap<&RoomKey, usize> = self
            .spaces
            .order
            .iter()
            .enumerate()
            .map(|(i, k)| (k, i))
            .collect();
        let mut roots: Vec<_> = self
            .rooms
            .rooms
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.room_type.as_deref() == Some("m.space")
                    && account.is_none_or(|a| a == r.account_id)
            })
            .map(|(i, _)| i)
            .collect();
        roots.sort_by_cached_key(|&i| {
            let room = &self.rooms.rooms[i];
            let key = RoomKey::from(room);
            (
                ranks.get(&key).copied().unwrap_or(usize::MAX),
                self.room_list_title(room).to_lowercase(),
                key.preference_entry(),
            )
        });
        roots
    }

    pub(crate) fn space_tree_enabled(&self) -> bool {
        self.room_filter != RoomFilter::Favorites
            && self.rooms.rooms.iter().any(|room| {
                room.room_type.as_deref() == Some("m.space")
                    && self
                        .active_account_filter()
                        .is_none_or(|account| account == room.account_id)
            })
    }

    /// Flat consumers need neither divider rows nor per-room favorite checks.
    pub(crate) fn visible_sidebar_room_indices(&self, account: Option<uuid::Uuid>) -> Vec<usize> {
        if self.room_filter == RoomFilter::Favorites
            || !self.rooms.rooms.iter().any(|room| {
                room.room_type.as_deref() == Some("m.space")
                    && account.is_none_or(|a| a == room.account_id)
            })
        {
            return self.eligible_room_indices(account);
        }
        self.sidebar_rows(account)
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::Room { index, .. } => Some(index),
                _ => None,
            })
            .collect()
    }

    /// Eligible targets include collapsed children. Numbered targets and next/
    /// previous room navigation instead use the projected visible leaf rows.
    /// A room that only holds image packs is eligible only while it is open.
    pub(crate) fn eligible_room_indices(&self, account: Option<uuid::Uuid>) -> Vec<usize> {
        self.rooms
            .rooms
            .iter()
            .enumerate()
            .filter(|(_, r)| account.is_none_or(|a| a == r.account_id))
            .filter(|(_, r)| r.room_type.as_deref() != Some("m.space"))
            .filter(|(i, r)| {
                self.rooms.selected == Some(*i) || (!is_pack_room(r) && self.room_passes_filter(r))
            })
            .map(|(i, _)| i)
            .collect()
    }

    pub(crate) fn sidebar_rows(&self, account: Option<uuid::Uuid>) -> Vec<SidebarRow> {
        let roots = self.ordered_space_indices(account);
        let candidates = self.eligible_room_indices(account);
        let mut rows = Vec::new();
        if roots.is_empty() || self.room_filter == RoomFilter::Favorites {
            self.append_room_rows(&mut rows, &candidates, false);
            return rows;
        }
        // Ownership is independent of collapse state, filters and HTTP completion
        // order: the first root in the canonical display order owns each child.
        let mut owner = HashMap::new();
        let mut provisional = false;
        for &index in &roots {
            let key = RoomKey::from(&self.rooms.rooms[index]);
            let state = self.spaces.children.get(&key);
            provisional |= state.is_none_or(|s| s.is_pending() || s.error.is_some());
            if let Some(children) = state.and_then(|s| s.children.as_ref()) {
                for child in children {
                    owner
                        .entry((key.account_id, child.as_str()))
                        .or_insert(index);
                }
            }
        }
        // Emptiness uses joined, owned leaves before filtering or collapse.
        // A filter hiding every match must not change membership knowledge.
        let mut joined_counts: HashMap<usize, usize> = HashMap::new();
        for (index, room) in self.rooms.rooms.iter().enumerate() {
            let hidden = is_pack_room(room) && self.rooms.selected != Some(index);
            if room.room_type.as_deref() != Some("m.space") && !hidden {
                if let Some(parent) = owner.get(&(room.account_id, room.room_id.as_str())) {
                    *joined_counts.entry(*parent).or_default() += 1;
                }
            }
        }
        let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut ungrouped = Vec::new();
        for index in candidates {
            let room = &self.rooms.rooms[index];
            match owner.get(&(room.account_id, room.room_id.as_str())) {
                Some(parent) => groups.entry(*parent).or_default().push(index),
                None => ungrouped.push(index),
            }
        }
        for index in roots {
            let room = &self.rooms.rooms[index];
            let key = RoomKey::from(room);
            let state = self.spaces.children.get(&key);
            let confirmed = state.is_some_and(|s| !s.is_pending() && s.error.is_none());
            if confirmed && !joined_counts.contains_key(&index) {
                continue;
            }
            let children = groups.remove(&index).unwrap_or_default();
            let loading = self
                .spaces
                .children
                .get(&key)
                .is_none_or(|s| s.children.is_none());
            if self.room_filter != RoomFilter::All
                && children.is_empty()
                && !loading
                && !self.room_passes_filter(room)
            {
                continue;
            }
            let reveal = matches!(self.room_filter, RoomFilter::Name(_) | RoomFilter::Unread)
                && !children.is_empty();
            let expanded = self
                .spaces
                .filter_expanded
                .get(&key)
                .copied()
                .unwrap_or(reveal || !self.spaces.collapsed.contains(&key));
            rows.push(SidebarRow::Space { index, expanded });
            if expanded {
                self.append_room_rows(&mut rows, &children, true);
            }
        }
        if !ungrouped.is_empty() {
            rows.push(SidebarRow::Ungrouped { provisional });
            self.append_room_rows(&mut rows, &ungrouped, false);
        }
        let mut number = 0;
        for row in &mut rows {
            if let SidebarRow::Room { number: n, .. } = row {
                number += 1;
                *n = number;
            }
        }
        rows
    }

    fn append_room_rows(&self, rows: &mut Vec<SidebarRow>, indices: &[usize], indented: bool) {
        let mut had_favorite = false;
        let mut divided = false;
        for (number, &index) in indices.iter().enumerate() {
            let favorite = self.is_room_pinned(&self.rooms.rooms[index]);
            if had_favorite && !favorite && !divided {
                rows.push(SidebarRow::Divider);
                divided = true;
            }
            had_favorite |= favorite;
            rows.push(SidebarRow::Room {
                index,
                indented,
                number: number + 1,
            });
        }
    }

    pub(crate) fn focused_sidebar_index(&self) -> Option<usize> {
        self.spaces
            .focus
            .as_ref()
            .and_then(|key| {
                self.rooms
                    .rooms
                    .iter()
                    .position(|r| r.account_id == key.account_id && r.room_id == key.room_id)
            })
            .or(self.rooms.selected)
    }

    pub(super) fn sidebar_timeline_in_flight_for(&self, key: &RoomKey) -> bool {
        self.spaces
            .timeline
            .as_ref()
            .is_some_and(|pending| pending.key == *key)
    }

    pub(crate) fn activate_sidebar_room(&mut self, index: usize) {
        let defer_until_markers = matches!(
            self.bootstrap,
            BootstrapStage::Rooms | BootstrapStage::DeviceState
        );
        self.prepare_room_selection(index);
        self.messages.selection = None;
        self.messages.scroll = usize::MAX;
        self.last_jump_ts = None;
        self.force_terminal_clear = true;
        self.thread_panel = None;
        if defer_until_markers {
            return;
        }
        self.sync_draft_on_room_change();
        let Some(tx) = self.spaces.tx.clone() else {
            return;
        };
        let room = self.rooms.rooms[index].clone();
        let room_key = RoomKey::from(&room);
        let client = self.client.clone();
        self.spaces.next_request += 1;
        let request = self.spaces.next_request;
        let task = tokio::spawn(async move {
            let (page, members) = tokio::join!(
                client.room_timeline(
                    room.account_id,
                    &room.room_id,
                    None,
                    None,
                    super::TIMELINE_LIMIT
                ),
                client.room_members(room.account_id, &room.room_id),
            );
            let _ = tx.send(SpaceOutcome::Timeline(Box::new(SidebarTimelineOutcome {
                room,
                request,
                page,
                members,
            })));
        });
        self.spaces.timeline = Some(PendingTimeline {
            request,
            key: room_key,
            abort: task.abort_handle(),
            live: Vec::new(),
            overflow: false,
        });
    }

    /// The HTTP snapshot can predate live events observed while it was in
    /// flight. Replay those frames through the ordinary event handler after
    /// installing the snapshot, including edits and reaction patches. If the
    /// bounded buffer fills, keep the live cache and refetch instead.
    pub(crate) fn queue_sidebar_live_event(&mut self, event: &EventDto) {
        let Some(pending) = self.spaces.timeline.as_mut() else {
            return;
        };
        if pending.key.account_id != event.account_id || pending.key.room_id != event.room_id {
            return;
        }
        if pending.live.len() >= 1000 {
            pending.overflow = true;
        } else {
            pending.live.push(event.clone());
        }
    }

    /// Headers are focus targets; section headings and dividers are skipped.
    pub(crate) fn handle_space_list_key(&mut self, key: KeyEvent) -> bool {
        if self.shortcuts.move_space_up.matches(key) {
            self.move_focused_space(-1);
            return true;
        }
        if self.shortcuts.move_space_down.matches(key) {
            self.move_focused_space(1);
            return true;
        }
        if (self.shortcuts.toggle_space.matches(key) || self.shortcuts.submit.matches(key))
            && self.toggle_focused_space()
        {
            return true;
        }
        if self.spaces.focus.is_some() {
            if self.shortcuts.pin_room.matches(key) {
                self.pin_focused_space();
                return true;
            }
            if self.shortcuts.unpin_room.matches(key) {
                self.status = Status::from(format!(
                    "spaces use ordering; move them with {} / {}",
                    self.shortcuts.move_space_up.label(),
                    self.shortcuts.move_space_down.label()
                ));
                return true;
            }
        }
        if key.modifiers != KeyModifiers::NONE {
            return false;
        }
        if matches!(key.code, KeyCode::Left | KeyCode::Right) {
            self.cancel_space_launch();
            self.spaces.navigation = None;
            let parent = self.spaces.focus.clone().or_else(|| {
                self.rooms
                    .selected
                    .and_then(|index| self.room_parent_key(index))
            });
            if let Some(parent) = parent {
                if key.code == KeyCode::Left {
                    self.set_space_expanded(&parent, false);
                    self.navigate_after_space(&parent);
                } else if self.spaces.focus.is_some() || !self.space_is_expanded(&parent) {
                    self.open_space_first_room(parent, false);
                }
            }
            return true;
        }
        let offset = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -(self.rooms.page_size.max(1) as isize),
            KeyCode::PageDown => self.rooms.page_size.max(1) as isize,
            KeyCode::Home => isize::MIN,
            KeyCode::End => isize::MAX,
            _ => return false,
        };
        self.cancel_space_launch();
        self.spaces.navigation = None;
        let rows = self.sidebar_rows(self.active_account_filter());
        let mut line = 0;
        let selectable: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                let item = row.index().map(|index| (index, line));
                line += row.height(self.frame.areas.rooms_wide);
                item
            })
            .collect();
        if selectable.is_empty() {
            return true;
        }
        let anchor = self.sidebar_anchor(&rows);
        let position = selectable
            .iter()
            .position(|(index, _)| rows.get(anchor).and_then(SidebarRow::index) == Some(*index))
            .unwrap_or(0);
        let next = if offset == isize::MIN {
            0
        } else if offset == isize::MAX {
            selectable.len() - 1
        } else if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let target = selectable[position].1.saturating_add_signed(offset);
            if offset > 0 {
                selectable
                    .iter()
                    .position(|(_, line)| *line >= target)
                    .unwrap_or(selectable.len() - 1)
            } else {
                selectable
                    .iter()
                    .rposition(|(_, line)| *line <= target)
                    .unwrap_or(0)
            }
        } else {
            position
                .saturating_add_signed(offset)
                .min(selectable.len() - 1)
        };
        let index = selectable[next].0;
        if self.rooms.rooms[index].room_type.as_deref() == Some("m.space") {
            self.spaces.focus = Some(RoomKey::from(&self.rooms.rooms[index]));
        } else {
            self.activate_sidebar_room(index);
        }
        true
    }

    pub(crate) fn toggle_focused_space(&mut self) -> bool {
        let Some(key) = self.spaces.focus.clone() else {
            return false;
        };
        self.cancel_space_launch();
        self.spaces.navigation = None;
        self.set_space_expanded(&key, !self.space_is_expanded(&key));
        true
    }

    fn space_is_expanded(&self, key: &RoomKey) -> bool {
        self.sidebar_rows(self.active_account_filter()).iter().any(|row| {
            matches!(row, SidebarRow::Space { index, expanded: true } if &RoomKey::from(&self.rooms.rooms[*index]) == key)
        })
    }

    fn set_space_expanded(&mut self, key: &RoomKey, expanded: bool) {
        if matches!(self.room_filter, RoomFilter::Name(_) | RoomFilter::Unread) {
            self.spaces.filter_expanded.insert(key.clone(), expanded);
            return;
        }
        if expanded {
            self.spaces.collapsed.remove(key);
        } else {
            self.spaces.collapsed.insert(key.clone());
        }
    }

    /// Viewport context is separate from explicit keyboard focus. A hidden
    /// active room anchors scrolling at its parent without selecting it.
    pub(crate) fn sidebar_anchor(&self, rows: &[SidebarRow]) -> usize {
        let focused = self.focused_sidebar_index();
        rows.iter()
            .position(|row| row.index() == focused && focused.is_some())
            .or_else(|| {
                self.rooms
                    .selected
                    .and_then(|index| self.room_parent_key(index))
                    .and_then(|parent| {
                        rows.iter().position(|row| {
                            matches!(row, SidebarRow::Space { index, .. }
                        if self.rooms.rooms[*index].account_id == parent.account_id
                            && self.rooms.rooms[*index].room_id == parent.room_id)
                        })
                    })
            })
            .unwrap_or(0)
    }

    fn joined_space(&self, key: &RoomKey) -> bool {
        self.rooms.rooms.iter().any(|room| {
            room.room_type.as_deref() == Some("m.space")
                && room.account_id == key.account_id
                && room.room_id == key.room_id
        })
    }

    fn first_space_room(&self, key: &RoomKey) -> Option<usize> {
        let rows = self.sidebar_rows(self.active_account_filter());
        let start = rows.iter().position(|row| {
            matches!(row, SidebarRow::Space { index, .. } if RoomKey::from(&self.rooms.rooms[*index]) == *key)
        })?;
        rows[start + 1..]
            .iter()
            .take_while(|row| {
                !matches!(row, SidebarRow::Space { .. } | SidebarRow::Ungrouped { .. })
            })
            .find_map(|row| match row {
                SidebarRow::Room { index, .. } => Some(*index),
                _ => None,
            })
    }

    /// Returns false for an empty/failed group. An unloaded group retains a
    /// keyed navigation intent, canceled by the next explicit navigation.
    fn open_space_first_room(&mut self, key: RoomKey, advance_if_empty: bool) -> bool {
        self.set_space_expanded(&key, true);
        self.spaces.focus = Some(key.clone());
        if let Some(index) = self.first_space_room(&key) {
            self.activate_sidebar_room(index);
        } else if self
            .spaces
            .children
            .get(&key)
            .is_none_or(|state| state.children.is_none() && state.error.is_none())
        {
            self.spaces.navigation = Some(SpaceNavigation {
                key,
                advance_if_empty,
            });
        } else {
            return false;
        }
        true
    }

    fn navigate_after_space(&mut self, key: &RoomKey) {
        let rows = self.sidebar_rows(self.active_account_filter());
        // A completed membership read can hide an empty destination header.
        // Locate the following section using canonical order even in that case.
        let roots = self.ordered_space_indices(self.active_account_filter());
        let Some(position) = roots
            .iter()
            .position(|index| RoomKey::from(&self.rooms.rooms[*index]) == *key)
        else {
            return;
        };
        let following = &roots[position + 1..];
        let start = rows
            .iter()
            .position(|row| match row {
                SidebarRow::Space { index, .. } => following.contains(index),
                SidebarRow::Ungrouped { .. } => true,
                _ => false,
            })
            .unwrap_or(rows.len());
        for row in &rows[start..] {
            match row {
                SidebarRow::Space { index, .. } => {
                    if self.open_space_first_room(RoomKey::from(&self.rooms.rooms[*index]), true) {
                        return;
                    }
                }
                SidebarRow::Room { index, .. } => {
                    self.activate_sidebar_room(*index);
                    return;
                }
                _ => {}
            }
        }
        self.spaces.focus = Some(key.clone());
        self.status = Status::from("space collapsed; no following room");
    }

    fn finish_space_navigation(&mut self) {
        let Some(navigation) = self.spaces.navigation.clone() else {
            return;
        };
        if self.spaces.focus.as_ref() != Some(&navigation.key)
            || !self.space_tree_enabled()
            || !self.joined_space(&navigation.key)
        {
            self.spaces.navigation = None;
            return;
        }
        if self
            .spaces
            .children
            .get(&navigation.key)
            .is_none_or(|state| state.children.is_none() && state.error.is_none())
        {
            return;
        }
        self.spaces.navigation = None;
        if let Some(index) = self.first_space_room(&navigation.key) {
            self.activate_sidebar_room(index);
        } else if navigation.advance_if_empty {
            self.navigate_after_space(&navigation.key);
        }
    }

    pub(crate) fn cancel_space_navigation(&mut self) {
        self.spaces.navigation = None;
    }

    pub(crate) fn room_parent_key(&self, index: usize) -> Option<RoomKey> {
        let room = &self.rooms.rooms[index];
        self.ordered_space_indices(self.active_account_filter())
            .into_iter()
            .map(|parent| RoomKey::from(&self.rooms.rooms[parent]))
            .find(|key| {
                key.account_id == room.account_id
                    && self
                        .spaces
                        .children
                        .get(key)
                        .and_then(|s| s.children.as_ref())
                        .is_some_and(|children| children.contains(&room.room_id))
            })
    }

    pub(crate) fn select_room_account(&mut self, index: usize) {
        let account_id = self.rooms.rooms[index].account_id;
        self.accounts.selected = self
            .accounts
            .accounts
            .iter()
            .position(|account| account.account_id == account_id)
            .map(super::AccountSelection::Account)
            .unwrap_or(super::AccountSelection::All);
    }

    /// Share selection cleanup with historical jumps without starting a competing timeline read.
    pub(crate) fn prepare_room_selection(&mut self, index: usize) {
        let next = RoomKey::from(&self.rooms.rooms[index]);
        if self
            .selected_room()
            .is_none_or(|room| RoomKey::from(room) != next)
        {
            self.note_user_room_choice();
        }
        self.cancel_space_launch();
        self.spaces.navigation = None;
        if let Some(pending) = self.spaces.timeline.take() {
            pending.abort.abort();
        }
        // The caller loads what it selects.
        self.unopened_room = None;
        self.rooms.selected = Some(index);
        if self
            .active_account_filter()
            .is_some_and(|account| account != self.rooms.rooms[index].account_id)
        {
            self.select_room_account(index);
        }
        self.reveal_room_parent(index);
    }

    pub(crate) fn reveal_room_parent(&mut self, index: usize) {
        self.spaces.focus = None;
        if let Some(key) = self.room_parent_key(index) {
            self.set_space_expanded(&key, true);
        }
    }

    pub(crate) fn reconcile_spaces(&mut self) {
        let present: HashSet<_> = self
            .ordered_space_indices(None)
            .into_iter()
            .map(|i| RoomKey::from(&self.rooms.rooms[i]))
            .collect();
        self.spaces.children.retain(|key, state| {
            if present.contains(key) {
                true
            } else {
                if let Some(task) = state.abort.take() {
                    task.abort();
                }
                false
            }
        });
        self.spaces.collapsed.retain(|key| present.contains(key));
        self.spaces
            .filter_expanded
            .retain(|key, _| present.contains(key));
        if self
            .spaces
            .navigation
            .as_ref()
            .is_some_and(|navigation| !present.contains(&navigation.key))
        {
            self.spaces.navigation = None;
        }
        if self.spaces.focus.as_ref().is_some_and(|key| {
            !present.contains(key)
                || self
                    .active_account_filter()
                    .is_some_and(|a| a != key.account_id)
        }) {
            self.spaces.focus = None;
        }
    }

    pub(crate) fn invalidate_space(&mut self, key: &RoomKey) {
        let Some(state) = self.spaces.children.get_mut(key) else {
            return;
        };
        // Below the cap, walk on the next sweep and keep the ladder position.
        if state.failures < HIERARCHY_MAX_FAILURES {
            state.invalidate();
            state.retry_at = None;
            return;
        }
        // At the cap, do not abort the in-flight walk and do not push the
        // deadline out. Aborting on every child event restarted the 240-second
        // wait and could starve the space until `/refresh`. The attempt
        // finishes. A success schedules one follow-up, and a failure keeps
        // its own delay. A child event while nothing is in flight still marks
        // the cache dirty and leaves the existing deadline alone.
        if state.inflight.is_some() {
            state.follow_up = true;
            return;
        }
        state.invalidate();
    }

    pub(crate) fn refresh_spaces(&mut self) {
        for state in self.spaces.children.values_mut() {
            state.invalidate();
            state.retry_at = None;
            // An explicit refresh starts the ladder over. The next failure
            // waits 30 seconds, including one that follows a budget cap.
            state.failures = 0;
        }
        self.spaces.order_read_again = true;
        self.spaces.order_retry_at = None;
    }

    /// Wait for the connection to settle before reconciling missed room and space changes.
    /// Reconnects preserve failed reads' retry deadlines; explicit refresh can still retry immediately.
    pub(crate) fn request_space_reconnect_refresh(&mut self, now: Instant) {
        self.spaces.reconnect_refresh_at = Some(now + Duration::from_secs(1));
    }

    fn sweep_space_reconnect_refresh(&mut self, now: Instant) {
        if self.spaces.reconnect_refresh_at.is_none_or(|at| now < at) {
            return;
        }
        self.spaces.reconnect_refresh_at = None;
        for state in self.spaces.children.values_mut() {
            state.invalidate();
        }
        self.spaces.order_read_again = true;
        self.request_rooms_refresh();
    }

    /// Visible roots and invalidated caches acquire worker permits. No task is
    /// spawned to wait for a permit, keeping both active work and queues bounded.
    pub(crate) fn sweep_spaces(&mut self, now: Instant) {
        self.sweep_space_reconnect_refresh(now);
        self.finish_space_launch(now);
        self.finish_space_navigation();
        self.sweep_space_order(now);
        if !self.space_tree_enabled()
            || (!self.rooms_panel_visible() && !self.space_launch_pending())
        {
            return;
        }
        let Some(tx) = self.spaces.tx.clone() else {
            return;
        };
        let rows = self.sidebar_rows(self.active_account_filter());
        let start = self.rooms.scroll.saturating_sub(LOOKAHEAD);
        let end = self
            .rooms
            .scroll
            .saturating_add(self.rooms.page_size)
            .saturating_add(LOOKAHEAD)
            .min(rows.len());
        // The containing root can be above the lookahead window while its
        // children remain visible. Keep its membership fresh as well.
        let header = sidebar_section_header(&rows, self.rooms.scroll);
        let launch_root = if self.space_launch_pending() {
            match self.launch_selection() {
                LaunchSelection::Waiting(root) => root,
                LaunchSelection::Ready(_) => None,
            }
        } else {
            None
        };
        let navigation_root = self
            .spaces
            .navigation
            .as_ref()
            .map(|navigation| navigation.key.clone());
        // Cached membership participates in ownership even off screen, and a
        // hidden empty root must be able to reappear after a live update.
        // Refresh invalidated caches through the same pool, with no tasks
        // waiting for permits and only a bounded set of candidate keys.
        let invalidated = self
            .spaces
            .children
            .iter()
            .filter(|(_, state)| {
                state.children.is_some()
                    && state.dirty
                    && state.inflight.is_none()
                    && state.retry_at.is_none_or(|at| now >= at)
            })
            .take(WORKERS)
            .map(|(key, _)| key.clone());
        let keys: Vec<_> = launch_root
            .into_iter()
            .chain(navigation_root)
            .chain(
                header
                    .map(|index| &rows[index])
                    .into_iter()
                    .chain(rows[start.min(end)..end].iter())
                    .filter_map(|row| {
                        if let SidebarRow::Space { index, .. } = row {
                            Some(RoomKey::from(&self.rooms.rooms[*index]))
                        } else {
                            None
                        }
                    }),
            )
            .chain(invalidated)
            .collect();
        for key in keys {
            if !self.joined_space(&key) {
                continue;
            }
            let state = self.spaces.children.entry(key.clone()).or_default();
            if state.inflight.is_some()
                || state.retry_at.is_some_and(|at| now < at)
                || (state.children.is_some() && !state.dirty)
            {
                continue;
            }
            let Ok(permit) = self.spaces.workers.clone().try_acquire_owned() else {
                break;
            };
            self.spaces.next_request += 1;
            let request = self.spaces.next_request;
            state.inflight = Some(request);
            state.dirty = false;
            let client = self.client.clone();
            let tx = tx.clone();
            let task = tokio::spawn(async move {
                let result = walk_space_children(&client, &key).await;
                let _ = tx.send(SpaceOutcome::Children {
                    key,
                    request,
                    result,
                });
                drop(permit);
            });
            state.abort = Some(task.abort_handle());
        }
    }

    fn sweep_space_order(&mut self, now: Instant) {
        if self.spaces.order_inflight || self.spaces.order_retry_at.is_some_and(|at| now < at) {
            return;
        }
        if !self.spaces.order_dirty && !self.spaces.order_read_again {
            return;
        }
        // Avoid a preference request on accounts with no spaces at all.
        if self.ordered_space_indices(None).is_empty() {
            return;
        }
        let Some(tx) = self.spaces.tx.clone() else {
            return;
        };
        self.spaces.order_inflight = true;
        let revision = self.spaces.order_revision;
        let client = self.client.clone();
        if self.spaces.order_dirty {
            let entries: Vec<_> = self
                .spaces
                .order
                .iter()
                .map(RoomKey::preference_entry)
                .collect();
            let device_id = self.device_id;
            tokio::spawn(async move {
                let result = client.put_space_order(device_id, &entries).await;
                let _ = tx.send(SpaceOutcome::OrderWrite { revision, result });
            });
        } else {
            self.spaces.order_read_again = false;
            tokio::spawn(async move {
                let result = client.space_order().await;
                let _ = tx.send(SpaceOutcome::OrderRead { revision, result });
            });
        }
    }

    pub(crate) fn move_focused_space(&mut self, offset: isize) {
        let Some(key) = self.spaces.focus.clone() else {
            return;
        };
        if !self.spaces.order_ready {
            self.status = Status::from("space order is still loading; try again");
            return;
        }
        let mut visible: Vec<_> = self
            .sidebar_rows(self.active_account_filter())
            .into_iter()
            .filter_map(|row| match row {
                SidebarRow::Space { index, .. } => Some(RoomKey::from(&self.rooms.rooms[index])),
                _ => None,
            })
            .collect();
        let Some(index) = visible.iter().position(|k| *k == key) else {
            return;
        };
        let next = index
            .saturating_add_signed(offset)
            .min(visible.len().saturating_sub(1));
        if next == index {
            return;
        }
        visible.swap(index, next);
        // Replace only the visible slots. Other accounts retain their rank;
        // temporarily absent keys are never discarded by a filtered move.
        let visible_keys: HashSet<_> = visible.iter().cloned().collect();
        let mut replacements = visible.iter();
        let mut order = Vec::new();
        for old in &self.spaces.order {
            if visible_keys.contains(old) {
                if let Some(key) = replacements.next() {
                    order.push(key.clone());
                }
            } else {
                order.push(old.clone());
            }
        }
        order.extend(replacements.cloned());
        self.spaces.order = order;
        self.space_order_edited();
    }

    fn space_order_edited(&mut self) {
        self.spaces.order_revision += 1;
        self.spaces.order_dirty = true;
        self.spaces.order_retry_at = None;
        self.status = Status::from("saving space order…");
    }

    fn pin_focused_space(&mut self) {
        let Some(key) = self.spaces.focus.clone() else {
            return;
        };
        if !self.spaces.order_ready {
            self.status = Status::from("space order is still loading; try again");
            return;
        }
        self.cancel_space_launch();
        let roots: Vec<_> = self
            .ordered_space_indices(None)
            .into_iter()
            .map(|index| RoomKey::from(&self.rooms.rooms[index]))
            .collect();
        if !roots.contains(&key) {
            return;
        }
        let mut order = vec![key.clone()];
        order.extend(self.spaces.order.iter().filter(|old| **old != key).cloned());
        let mut seen: HashSet<_> = order.iter().cloned().collect();
        order.extend(roots.into_iter().filter(|root| seen.insert(root.clone())));
        if order != self.spaces.order {
            self.spaces.order = order;
            self.space_order_edited();
        }
    }

    pub(crate) fn apply_preferences_changed(&mut self, frame: PreferencesChangedDto) {
        if frame.key != "space_order" || frame.device_id == self.device_id {
            return;
        }
        let Ok(order) = parse_order(frame.value) else {
            return;
        };
        if self.spaces.order_dirty {
            self.spaces.order_read_again = true;
            return;
        }
        self.spaces.order = order;
        self.spaces.order_ready = true;
        self.spaces.order_revision += 1;
        self.spaces.order_error = None;
        self.spaces.order_retry_at = None;
        self.spaces.order_failures = 0;
    }

    pub(crate) fn apply_space_outcome(&mut self, outcome: SpaceOutcome) {
        self.apply_space_outcome_at(outcome, Instant::now());
    }

    pub(crate) fn apply_space_outcome_at(&mut self, outcome: SpaceOutcome, now: Instant) {
        match outcome {
            SpaceOutcome::Timeline(outcome) => {
                if self.spaces.timeline.as_ref().map(|pending| pending.request)
                    != Some(outcome.request)
                {
                    return;
                }
                let pending = self
                    .spaces
                    .timeline
                    .take()
                    .expect("checked pending timeline");
                let outcome_key = RoomKey::from(&outcome.room);
                if self.selected_room().map(RoomKey::from) != Some(outcome_key.clone())
                    || self.last_jump_ts.is_some()
                    || self.thread_panel.is_some()
                {
                    self.drop_join_timeline_claim(&outcome_key);
                    return;
                }
                if pending.overflow {
                    if let Some(index) = self.rooms.selected {
                        self.activate_sidebar_room(index);
                    }
                    return;
                }
                match outcome.page {
                    Ok(page) => {
                        // Frames drawn while the fetch was in flight settled
                        // the pin-to-bottom sentinel against the layout that
                        // was on screen then, so pin again for this page. A
                        // selection made meanwhile keeps its own position.
                        if self.messages.selection.is_none() {
                            self.messages.scroll = usize::MAX;
                        }
                        self.apply_timeline_page(
                            &outcome.room,
                            page,
                            outcome.members.ok().as_deref(),
                        );
                        for event in pending.live {
                            let action = self.handle_live_frame(crate::api::LiveFrame::Timeline(
                                Box::new(event),
                            ));
                            if action == super::LiveFrameAction::RefreshRooms {
                                self.request_rooms_refresh();
                            }
                        }
                    }
                    Err(err) => {
                        let message = self.consume_join_timeline_failure(&err.to_string());
                        if !self.is_mid_command() {
                            self.status = Status::from(message);
                        }
                    }
                }
            }
            SpaceOutcome::Children {
                key,
                request,
                result,
            } => {
                let report_debug = self.display.debug && !self.is_mid_command();
                let Some(state) = self.spaces.children.get_mut(&key) else {
                    return;
                };
                if state.inflight != Some(request) {
                    return;
                }
                state.inflight = None;
                state.abort = None;
                // A live invalidation during a GET requires another GET; the
                // first response may predate a removal and cannot settle it.
                // Drop a follow-up flag with that discarded attempt.
                if state.dirty {
                    state.follow_up = false;
                    return;
                }
                match result {
                    Ok(children) => {
                        let follow_up = state.follow_up;
                        state.follow_up = false;
                        state.children = Some(children);
                        state.error = None;
                        state.retry_at = None;
                        state.failures = 0;
                        if follow_up {
                            // The links changed during this walk. One more walk,
                            // now that the count is clear. Further child events
                            // use the below-cap path.
                            state.dirty = true;
                        }
                    }
                    Err(failure) => {
                        // The next walk reads the current links. A child event
                        // during this attempt does not add another delay.
                        state.follow_up = false;
                        let budget = matches!(failure, WalkFailure::Budget(_));
                        let error = failure.to_string();
                        state.error = Some(error.clone());
                        state.failures = if budget {
                            HIERARCHY_MAX_FAILURES
                        } else {
                            state.failures.saturating_add(1).min(HIERARCHY_MAX_FAILURES)
                        };
                        let delay = hierarchy_retry_delay(state.failures);
                        state.dirty = true;
                        state.retry_at = Some(now + delay);
                        if report_debug {
                            self.status = Status::Debug(format!(
                                "space membership incomplete: account_id={} room_id={}: {error}; retry in {}s",
                                key.account_id,
                                key.room_id,
                                delay.as_secs()
                            ));
                        }
                    }
                }
            }
            SpaceOutcome::OrderRead { revision, result } => {
                self.spaces.order_inflight = false;
                if revision != self.spaces.order_revision || self.spaces.order_dirty {
                    return;
                }
                match result {
                    Ok(preference) => match parse_order(preference.value) {
                        Ok(order) => {
                            self.spaces.order = order;
                            self.spaces.order_ready = true;
                            self.spaces.order_error = None;
                            self.spaces.order_failures = 0;
                        }
                        Err(error) => self.space_order_failed(error),
                    },
                    Err(err) if err.is_not_found() => {
                        self.spaces.order.clear();
                        self.spaces.order_ready = true;
                        self.spaces.order_error = None;
                    }
                    Err(err) => self.space_order_failed(err.to_string()),
                }
            }
            SpaceOutcome::OrderWrite { revision, result } => {
                self.spaces.order_inflight = false;
                match result {
                    Ok(()) => {
                        if revision == self.spaces.order_revision {
                            self.spaces.order_dirty = false;
                            self.spaces.order_error = None;
                            self.spaces.order_failures = 0;
                            self.spaces.order_retry_at = None;
                            if !self.is_mid_command() {
                                self.status = Status::from("saved space order");
                            }
                        }
                    }
                    Err(err) => self.space_order_failed(err.to_string()),
                }
            }
        }
    }

    fn space_order_failed(&mut self, error: String) {
        self.spaces.order_error = Some(error);
        self.spaces.order_read_again = true;
        self.spaces.order_failures = self.spaces.order_failures.saturating_add(1);
        let seconds = (1u64 << self.spaces.order_failures.saturating_sub(1).min(5)).min(30);
        self.spaces.order_retry_at = Some(Instant::now() + Duration::from_secs(seconds));
        if !self.is_mid_command() {
            self.status = Status::from("could not save/load space order; retrying");
        }
    }
}

#[cfg(test)]
mod tests;
