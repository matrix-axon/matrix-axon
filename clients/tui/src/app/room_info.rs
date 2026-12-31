//! Room information for the `/whereami` popup (ADR 0114): the cached-state
//! reads Axon already serves, fetched off the event loop and rendered without
//! turning "Axon does not know" into "the room does not have one".

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use unicode_width::UnicodeWidthChar;

use super::render::format_time;
use super::{App, Mode, PopupKind, RoomKey};
use crate::api::{
    ApiError, DetailRefreshDto, DetailRefreshState, DirectoryVisibility, HomeserverDetailDto,
    HomeserverDetailStatus, MetadataSnapshot, RoomCreationContent, RoomDetailSource, RoomDto,
    RoomHomeserverDetailsDto, RoomIdentityChange, RoomInfoDto, RoomJoinRulesContent,
    RoomMetadataDto, RoomPowerLevelsContent, RoomUpgradeDto, SnapshotStatus,
};
use crate::config::{ColorScheme, TimeFormat};

mod members;

use members::{render_member_section, MemberList, MemberRead, MemberUpdate};

/// Retry failed HTTP reads after 30 seconds, doubling up to four minutes.
/// Successful reads have no periodic refresh; frames and reconnects invalidate them.
const ROOM_INFO_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const ROOM_INFO_MAX_FAILURES: u8 = 4;

/// Coalesce membership snapshot invalidations independently of member counts.
const ROOM_INFO_MEMBER_DEBOUNCE: Duration = Duration::from_secs(2);
const ROOM_INFO_MEMBER_DEBOUNCE_CAP: Duration = Duration::from_secs(10);
const MEMBER_SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
const MEMBER_PREFETCH_ROWS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Metadata,
    Info,
    Homeserver,
    Upgrade,
    Members,
}

impl Source {
    const ALL: [Self; 5] = [
        Self::Metadata,
        Self::Info,
        Self::Homeserver,
        Self::Upgrade,
        Self::Members,
    ];
}

/// Scheduling belongs to a source, so a slow or failing roster cannot block
/// metadata. A running request retains at most one invalidation.
#[derive(Debug, Default)]
struct ReadState {
    request: Option<u64>,
    dirty: bool,
    retry_at: Option<Instant>,
    failures: u8,
    reconnect_bypassed: bool,
}

impl ReadState {
    fn invalidate(&mut self) {
        self.dirty = true;
    }

    fn ready(&self, now: Instant) -> bool {
        self.request.is_none() && self.dirty && self.retry_at.is_none_or(|at| now >= at)
    }
}

/// A pasted Matrix ID or display name fits. Anything longer cannot be a
/// substring of a field this short, and a huge paste must not be stored.
/// The longest query a popup list filter keeps (`/whereami`, `/space`).
pub(super) const MEMBER_FILTER_MAX_CHARS: usize = 1024;

/// One read's last good value, kept when a later refresh fails so the popup
/// does not go blank over a transient error.
#[derive(Debug)]
pub(crate) struct Part<T> {
    pub(crate) value: Option<T>,
    refresh: ReadState,
    /// Last failure, retained until this source succeeds.
    pub(crate) failure: Option<ReadFailure>,
}

/// Why a read produced nothing. The popup words these differently: retrying
/// helps one and not the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFailure {
    /// HTTP 404: this axon predates the endpoint.
    Unsupported,
    /// Transport error, timeout, oversized or undecodable response.
    Failed,
}

impl From<ApiError> for ReadFailure {
    fn from(err: ApiError) -> Self {
        match err.is_not_found() {
            true => ReadFailure::Unsupported,
            false => ReadFailure::Failed,
        }
    }
}

impl<T> Default for Part<T> {
    fn default() -> Self {
        Self {
            value: None,
            refresh: ReadState::default(),
            failure: None,
        }
    }
}

impl<T> Part<T> {
    fn settle(&mut self, result: Result<T, ReadFailure>) {
        match result {
            Ok(value) => {
                self.value = Some(value);
                self.failure = None;
            }
            Err(failure) => self.failure = Some(failure),
        }
    }
}

#[derive(Debug)]
pub(crate) struct RoomInfoState {
    pub(crate) key: RoomKey,
    pub(crate) metadata: Part<RoomMetadataDto>,
    pub(crate) info: Part<RoomInfoDto>,
    pub(crate) homeserver: Part<RoomHomeserverDetailsDto>,
    pub(crate) upgrade: Part<RoomUpgradeDto>,
    members: Part<MemberList>,
    member_search_at: Option<Instant>,
    /// The server's retry timestamp and the local deadline it has armed.
    member_retry: Option<MemberRetry>,
    member_appending: bool,
    member_initial_page_laid_out: bool,
    member_time_format: TimeFormat,
    /// Member section rendered when a read settles or the filter changes.
    /// Frames do not sort or format the roster again. Private so that only
    /// `store_member_lines` writes it, which also clears `member_rows`.
    member_lines: Vec<String>,
    member_line_starts: Vec<usize>,
    /// `member_lines` as popup rows, styled and wrapped for one width and
    /// colour scheme. A roster of thousands is wrapped once, not every frame
    /// (#1444). Cleared whenever `member_lines` is rebuilt.
    member_rows: Option<MemberRows>,
    /// Server-side substring search. An empty query requests the roster.
    /// Kept across same-room refreshes and reopening.
    pub(crate) member_filter: String,
    /// The filter prompt is taking keystrokes. Scroll keys still move the popup.
    pub(crate) member_filter_editing: bool,
    member_viewport: MemberViewport,
}

#[derive(Debug)]
struct MemberRetry {
    server_at: i64,
    local_at: Option<Instant>,
}

#[derive(Debug, Default)]
struct MemberViewport {
    scroll: usize,
    anchor: Option<MemberAnchor>,
}

#[derive(Debug)]
struct MemberAnchor {
    user_id: String,
    row_in_member: usize,
}

#[derive(Debug)]
struct MemberRows {
    width: usize,
    colors: ColorScheme,
    rows: Vec<Line<'static>>,
    member_ranges: Vec<Range<usize>>,
}

/// The member section when the cached room information is for another room.
pub(crate) const MEMBER_LIST_NOT_LOADED: &str = "Member list: not loaded";

impl RoomInfoState {
    /// The member section as plain text, before styling and wrapping.
    #[cfg(test)]
    pub(crate) fn member_lines(&self) -> &[String] {
        &self.member_lines
    }

    /// The member section as popup rows for `width` columns, rebuilt only when
    /// the section, the width, or the colours have changed since last time.
    pub(crate) fn member_rows(
        &mut self,
        width: usize,
        colors: &ColorScheme,
        time_format: TimeFormat,
    ) -> &[Line<'static>] {
        if self.member_time_format != time_format {
            self.member_time_format = time_format;
            store_member_lines(self);
        }
        let current = self
            .member_rows
            .as_ref()
            .is_some_and(|cached| cached.width == width && cached.colors == *colors);
        if !current {
            let mut rows = Vec::new();
            let mut member_ranges = Vec::new();
            let mut starts = self.member_line_starts.iter().copied().peekable();
            for (index, line) in self.member_lines.iter().enumerate() {
                let start = rows.len();
                rows.extend(wrap_styled_line(styled_line(line.clone(), colors), width));
                if starts.next_if_eq(&index).is_some() {
                    member_ranges.push(start..rows.len());
                }
            }
            self.member_rows = Some(MemberRows {
                width,
                colors: colors.clone(),
                rows,
                member_ranges,
            });
        }
        self.member_rows
            .as_ref()
            .map_or(&[], |cached| cached.rows.as_slice())
    }

    fn restore_member_scroll(&self, section_start: usize) -> Option<usize> {
        let anchor = self.member_viewport.anchor.as_ref()?;
        let index = *self
            .members
            .value
            .as_ref()?
            .positions
            .get(&anchor.user_id)?;
        let range = self.member_rows.as_ref()?.member_ranges.get(index)?;
        Some(section_start + range.start + anchor.row_in_member.min(range.len().saturating_sub(1)))
    }

    fn remember_member_scroll(
        &mut self,
        scroll: usize,
        section_start: usize,
        height: usize,
    ) -> Option<usize> {
        let mut anchor = None;
        let mut rows_to_tail = None;
        if let (Some(list), Some(cache)) = (&self.members.value, &self.member_rows) {
            // Keep the first visible member at the top of the refreshed slice
            // even when the rows above it changed height or moved.
            if let Some(relative) = scroll.checked_sub(section_start) {
                let index = cache
                    .member_ranges
                    .partition_point(|range| range.end <= relative);
                if let Some((member, range)) = list.page.members.get(index).zip(
                    cache
                        .member_ranges
                        .get(index)
                        .filter(|range| range.contains(&relative)),
                ) {
                    anchor = Some(MemberAnchor {
                        user_id: member.user_id.clone(),
                        row_in_member: relative.saturating_sub(range.start),
                    });
                }
            }
            let viewport_end = scroll.saturating_add(height);
            if let Some(last) = cache
                .member_ranges
                .last()
                .filter(|_| viewport_end > section_start)
            {
                rows_to_tail = Some((section_start + last.end).saturating_sub(viewport_end));
            }
        }
        self.member_viewport = MemberViewport { scroll, anchor };
        rows_to_tail
    }

    fn arm_member_retry(&mut self, now: Instant, now_ms: i64) {
        let refresh = self
            .members
            .value
            .as_ref()
            .filter(|list| !list.page.complete)
            .map(|list| &list.page.snapshot.refresh);
        let Some(server_at) = refresh
            .filter(|refresh| refresh.state == DetailRefreshState::Idle)
            .and_then(|refresh| refresh.next_attempt_at)
        else {
            self.member_retry = None;
            return;
        };
        if self
            .member_retry
            .as_ref()
            .is_none_or(|retry| retry.server_at != server_at)
        {
            let wait =
                Duration::from_millis(server_at.saturating_sub(now_ms).max(0).unsigned_abs());
            self.member_retry = Some(MemberRetry {
                server_at,
                local_at: now.checked_add(wait.max(Duration::from_secs(5))),
            });
        }
    }
}

#[derive(Debug)]
struct IdentityPopup {
    room: RoomKey,
    rows: Vec<RoomIdentityChange>,
    selected: Option<usize>,
    commands_reviewed: bool,
    result: Option<String>,
}

/// Room information for the selected room. The `/info` projection stays active
/// for identity warnings while the popup is closed. Reopening `/whereami` in
/// the same room shows the cached details while they refresh.
#[derive(Debug, Default)]
pub(crate) struct RoomInfoCache {
    reviewed_identities: Vec<RoomIdentityChange>,
    identity_popup: Option<IdentityPopup>,
    identity_action_inflight: bool,
    identity_action_result: Option<(RoomKey, String)>,
    pub(crate) state: Option<RoomInfoState>,
    generation: u64,
    /// One abort handle per source; a key change or close drains them all.
    reads: HashMap<Source, AbortHandle>,
    /// `None` until the main loop wires the channel (and in unit tests).
    pub(crate) tx: Option<mpsc::UnboundedSender<RoomInfoOutcome>>,
    /// When a paused membership burst may refresh the popup.
    /// Each new members frame pushes this forward, but not past
    /// `member_refresh_not_after`.
    member_refresh_at: Option<Instant>,
    /// The membership burst cannot defer its refresh past this instant.
    member_refresh_not_after: Option<Instant>,
}

impl RoomInfoState {
    fn refresh(&mut self, source: Source) -> &mut ReadState {
        match source {
            Source::Metadata => &mut self.metadata.refresh,
            Source::Info => &mut self.info.refresh,
            Source::Homeserver => &mut self.homeserver.refresh,
            Source::Upgrade => &mut self.upgrade.refresh,
            Source::Members => &mut self.members.refresh,
        }
    }
}

impl RoomInfoCache {
    fn abort_reads(&mut self, keep_info: bool) {
        self.reads.retain(|source, read| {
            if keep_info && *source == Source::Info {
                true
            } else {
                read.abort();
                false
            }
        });
        if let Some(state) = self.state.as_mut() {
            let members_loading = state.member_search_at.is_some()
                || (state.members.value.is_none() && state.members.refresh.request.is_some());
            for source in Source::ALL {
                if keep_info && source == Source::Info {
                    continue;
                }
                let read = state.refresh(source);
                read.request = None;
                read.dirty = false;
            }
            state.member_search_at = None;
            state.member_retry = None;
            if members_loading || state.member_appending {
                state.member_appending = false;
                store_member_lines(state);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum RoomInfoPart {
    /// Boxed: eight snapshots dwarf the other reads.
    Metadata(Result<Box<RoomMetadataDto>, ReadFailure>),
    Info(Result<RoomInfoDto, ReadFailure>),
    Homeserver(Result<RoomHomeserverDetailsDto, ReadFailure>),
    Upgrade(Result<RoomUpgradeDto, ReadFailure>),
    Members(Result<MemberUpdate, ReadFailure>),
}

impl RoomInfoPart {
    fn source(&self) -> Source {
        match self {
            Self::Metadata(_) => Source::Metadata,
            Self::Info(_) => Source::Info,
            Self::Homeserver(_) => Source::Homeserver,
            Self::Upgrade(_) => Source::Upgrade,
            Self::Members(_) => Source::Members,
        }
    }

    fn failure(&self) -> Option<ReadFailure> {
        match self {
            Self::Metadata(result) => result.as_ref().err().copied(),
            Self::Info(result) => result.as_ref().err().copied(),
            Self::Homeserver(result) => result.as_ref().err().copied(),
            Self::Upgrade(result) => result.as_ref().err().copied(),
            Self::Members(result) => result.as_ref().err().copied(),
        }
    }
}

/// One completed read.
#[derive(Debug)]
pub(crate) struct RoomInfoOutcome {
    pub(crate) key: RoomKey,
    pub(crate) generation: u64,
    pub(crate) part: RoomInfoPart,
}

impl App {
    /// Fetch each idle source for one room. Changing the key cancels all old
    /// requests before allocating the next room's state.
    pub(crate) fn request_room_info(&mut self, key: RoomKey) {
        self.track_room_info(key);
        if let Some(state) = self.room_info.state.as_mut() {
            for source in Source::ALL {
                let read = state.refresh(source);
                if read.request.is_none() {
                    read.invalidate();
                }
            }
        }
        self.start_room_info_reads(Instant::now());
    }

    fn track_room_info(&mut self, key: RoomKey) {
        if self
            .room_info
            .state
            .as_ref()
            .is_none_or(|state| state.key != key)
        {
            self.room_info.abort_reads(false);
            self.clear_member_refresh();
            self.room_info.reviewed_identities.clear();
            self.room_info.state = Some(RoomInfoState {
                key,
                metadata: Part::default(),
                info: Part::default(),
                homeserver: Part::default(),
                upgrade: Part::default(),
                members: Part::default(),
                member_search_at: None,
                member_retry: None,
                member_appending: false,
                member_initial_page_laid_out: false,
                member_time_format: self.display.time_format,
                member_lines: Vec::new(),
                member_line_starts: Vec::new(),
                member_rows: None,
                member_filter: String::new(),
                member_filter_editing: false,
                member_viewport: MemberViewport::default(),
            });
            if let Some(state) = self.room_info.state.as_mut() {
                state.info.refresh.invalidate();
            }
        }
    }

    fn start_room_info_reads(&mut self, now: Instant) {
        let Some(tx) = self.room_info.tx.clone() else {
            return;
        };
        let Some(state) = self.room_info.state.as_mut() else {
            return;
        };
        let mut members_started = false;
        for source in Source::ALL {
            if (source == Source::Members && state.member_search_at.is_some())
                || !state.refresh(source).ready(now)
            {
                continue;
            }
            self.room_info.generation += 1;
            let generation = self.room_info.generation;
            let read = state.refresh(source);
            if read.retry_at.is_some_and(|at| now >= at) {
                read.reconnect_bypassed = false;
            }
            read.request = Some(generation);
            read.dirty = false;
            read.retry_at = None;
            let (client, tx, key) = (self.client.clone(), tx.clone(), state.key.clone());
            let members = (source == Source::Members).then(|| {
                (
                    MemberRead::new(state.members.value.as_ref(), state.member_appending),
                    state.member_filter.trim().to_owned(),
                )
            });
            let task = tokio::spawn(async move {
                let part = match source {
                    Source::Metadata => RoomInfoPart::Metadata(
                        client
                            .room_metadata(key.account_id, &key.room_id)
                            .await
                            .map(Box::new)
                            .map_err(ReadFailure::from),
                    ),
                    Source::Info => RoomInfoPart::Info(
                        client
                            .room_info(key.account_id, &key.room_id)
                            .await
                            .map_err(ReadFailure::from),
                    ),
                    Source::Homeserver => RoomInfoPart::Homeserver(
                        client
                            .room_homeserver_details(key.account_id, &key.room_id)
                            .await
                            .map_err(ReadFailure::from),
                    ),
                    Source::Upgrade => RoomInfoPart::Upgrade(
                        client
                            .room_upgrade(key.account_id, &key.room_id)
                            .await
                            .map_err(ReadFailure::from),
                    ),
                    Source::Members => {
                        let (read, query) =
                            members.expect("member read has a query and paging plan");
                        RoomInfoPart::Members(read.run(&client, &key, &query).await)
                    }
                };
                let _ = tx.send(RoomInfoOutcome {
                    key,
                    generation,
                    part,
                });
            });
            self.room_info.reads.insert(source, task.abort_handle());
            members_started |= source == Source::Members;
        }
        if members_started && (state.members.value.is_none() || state.member_appending) {
            store_member_lines(state);
        }
    }

    /// Opening explicitly permits a retry of every source, including those
    /// whose previous HTTP request failed. Values and errors stay until settled.
    pub(crate) fn open_room_info(&mut self, key: RoomKey) {
        self.room_info
            .abort_reads(self.room_info_for_selected().is_some());
        if let Some(state) = self
            .room_info
            .state
            .as_mut()
            .filter(|state| state.key == key)
        {
            for source in Source::ALL {
                let read = state.refresh(source);
                read.retry_at = None;
                read.reconnect_bypassed = false;
            }
        }
        self.request_room_info(key);
    }

    /// Track the selected room's /info projection for identity warnings.
    /// Other sources run only while /whereami is open.
    /// After a successful read, wait for a trigger instead of polling.
    pub(crate) fn poll_room_info(&mut self, now: Instant) {
        let Some(key) = self.selected_room_key() else {
            self.cancel_room_info_refresh();
            self.room_info.state = None;
            self.room_info.reviewed_identities.clear();
            return;
        };
        if !self.room_info_popup_is_open() {
            self.cancel_room_info_refresh();
            self.track_room_info(key);
            self.start_room_info_reads(now);
            return;
        }
        if self.room_info_for_selected().is_none() {
            self.popup_scroll = 0;
            self.reveal_room_info_members = false;
            self.request_room_info(key);
            return;
        }
        if self.room_info.member_refresh_at.is_some_and(|at| now >= at) {
            self.clear_member_refresh();
            if let Some(state) = self.room_info.state.as_mut() {
                state.members.refresh.invalidate();
            }
        }
        if let Some(state) = self.room_info.state.as_mut() {
            if state.member_search_at.is_some_and(|at| now >= at) {
                state.member_search_at = None;
            }
            if let Some(retry) = state
                .member_retry
                .as_mut()
                .filter(|retry| retry.local_at.is_some_and(|at| now >= at))
            {
                retry.local_at = None;
                state.members.refresh.invalidate();
            }
        }
        self.start_room_info_reads(now);
    }

    /// Reconnect repairs missed /info frames and refreshes any open room popup.
    /// Each failing source permits one early reconnect retry per backoff window.
    pub(crate) fn note_room_info_reconnect(&mut self, now: Instant) {
        let popup_open = self.room_info_popup_is_open();
        if let Some(key) = self.selected_room_key() {
            self.track_room_info(key);
        }
        if let Some(state) = self.room_info.state.as_mut() {
            for source in Source::ALL {
                if !popup_open && source != Source::Info {
                    continue;
                }
                let read = state.refresh(source);
                if read.retry_at.is_some() && !read.reconnect_bypassed {
                    read.retry_at = None;
                    read.reconnect_bypassed = true;
                }
                read.invalidate();
            }
        }
        self.poll_room_info(now);
    }

    /// The explicit refresh shortcut bypasses failure backoff while retaining
    /// the visible values, filter, and scroll position.
    pub(crate) fn refresh_room_info(&mut self, now: Instant) {
        let popup_open = self.room_info_popup_is_open();
        if let Some(key) = self.selected_room_key() {
            self.track_room_info(key);
        }
        if let Some(state) = self.room_info.state.as_mut() {
            for source in Source::ALL {
                if !popup_open && source != Source::Info {
                    continue;
                }
                let read = state.refresh(source);
                read.retry_at = None;
                read.reconnect_bypassed = false;
                read.invalidate();
            }
        }
        self.poll_room_info(now);
    }

    pub(crate) fn note_room_details_changed(
        &mut self,
        key: &RoomKey,
        sources: &[RoomDetailSource],
        now: Instant,
    ) {
        if self.selected_room_key().as_ref() != Some(key) {
            return;
        }
        let popup_open = self.room_info_popup_is_open();
        self.track_room_info(key.clone());
        if popup_open && sources.contains(&RoomDetailSource::Members) {
            self.schedule_member_refresh(now);
        }
        if let Some(state) = self
            .room_info
            .state
            .as_mut()
            .filter(|state| &state.key == key)
        {
            for source in sources {
                let source = match source {
                    RoomDetailSource::Metadata if popup_open => Source::Metadata,
                    RoomDetailSource::MemberCounts if popup_open => Source::Info,
                    RoomDetailSource::HomeserverDetails if popup_open => Source::Homeserver,
                    RoomDetailSource::IdentityChanges => Source::Info,
                    _ => continue,
                };
                state.refresh(source).invalidate();
            }
        }
        self.poll_room_info(now);
    }

    /// The upgrade chain still needs timeline hints. The other sources use
    /// their persisted-state notifications.
    pub(crate) fn note_room_info_timeline_event(
        &mut self,
        key: &RoomKey,
        event_type: &str,
        now: Instant,
    ) {
        if !self.room_info_popup_is_open() || self.selected_room_key().as_ref() != Some(key) {
            return;
        }
        if matches!(
            event_type,
            "m.room.tombstone" | "m.room.redaction" | "m.room.create"
        ) {
            if let Some(state) = self.room_info.state.as_mut() {
                state.upgrade.refresh.invalidate();
            }
        }
        self.poll_room_info(now);
    }

    /// Cancel popup-only reads and retries. Keep /info active for the selected
    /// room, and preserve last values, errors, retry history, and the filter.
    pub(crate) fn cancel_room_info_refresh(&mut self) {
        self.room_info
            .abort_reads(self.room_info_for_selected().is_some());
        self.clear_member_refresh();
    }

    fn clear_member_refresh(&mut self) {
        self.room_info.member_refresh_at = None;
        self.room_info.member_refresh_not_after = None;
    }

    fn schedule_member_refresh(&mut self, now: Instant) {
        let not_after = self
            .room_info
            .member_refresh_not_after
            .unwrap_or(now + ROOM_INFO_MEMBER_DEBOUNCE_CAP);
        self.room_info.member_refresh_not_after = Some(not_after);
        self.room_info.member_refresh_at = Some((now + ROOM_INFO_MEMBER_DEBOUNCE).min(not_after));
    }

    fn room_info_popup_is_open(&self) -> bool {
        matches!(self.mode, Mode::Popup(PopupKind::RoomInfo))
    }

    pub(crate) fn apply_room_info_outcome(&mut self, outcome: RoomInfoOutcome) {
        self.apply_room_info_outcome_at(outcome, Instant::now());
    }

    pub(crate) fn apply_room_info_outcome_at(&mut self, outcome: RoomInfoOutcome, now: Instant) {
        let source = outcome.part.source();
        let failure = outcome.part.failure();
        let Some(state) = self.room_info.state.as_mut() else {
            return;
        };
        if state.key != outcome.key || state.refresh(source).request != Some(outcome.generation) {
            return;
        }
        self.room_info.reads.remove(&source);
        let read = state.refresh(source);
        read.request = None;
        if failure == Some(ReadFailure::Failed) {
            read.failures = read.failures.saturating_add(1).min(ROOM_INFO_MAX_FAILURES);
            read.retry_at = Some(now + ROOM_INFO_RETRY_INTERVAL * (1 << (read.failures - 1)));
            read.dirty = true;
        } else {
            read.failures = 0;
            read.retry_at = None;
            read.reconnect_bypassed = false;
        }
        match outcome.part {
            RoomInfoPart::Metadata(result) => state.metadata.settle(result.map(|value| *value)),
            RoomInfoPart::Info(result) => state.info.settle(result),
            RoomInfoPart::Homeserver(result) => state.homeserver.settle(result),
            RoomInfoPart::Upgrade(result) => state.upgrade.settle(result),
            RoomInfoPart::Members(result) => {
                state.member_appending = false;
                state.members.failure = failure;
                if let Ok(update) = result {
                    update.apply(&mut state.members.value);
                    state.arm_member_retry(now, chrono::Utc::now().timestamp_millis());
                }
                store_member_lines(state);
            }
        }
        // Follow up after all hints received during this source's request. A
        // different source need not settle first. Failed reads wait for retry_at.
        if self.room_info_for_selected().is_some() {
            self.start_room_info_reads(now);
        }
    }

    pub(super) fn room_identity_changes(
        &self,
    ) -> Option<impl Iterator<Item = &RoomIdentityChange>> {
        let changes = self
            .room_info_for_selected()?
            .info
            .value
            .as_ref()?
            .identity_changes
            .as_deref()?;
        Some(changes.iter().filter(|change| {
            change.kind != crate::api::IdentityChangeKind::Unrecognized
                && ruma::UserId::parse(&change.user_id).is_ok()
                && !change
                    .user_id
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace() || super::is_bidi_control(ch))
        }))
    }

    pub(crate) fn has_room_identity_changes(&self) -> bool {
        self.room_identity_changes()
            .is_some_and(|mut changes| changes.next().is_some())
    }

    fn room_identity_snapshot_is_current(&self) -> bool {
        self.room_info_for_selected().is_some_and(|state| {
            !state.info.refresh.dirty
                && state.info.refresh.request.is_none()
                && state.info.failure.is_none()
        })
    }

    pub(super) fn room_identity_change_is_reviewed(&self, change: &RoomIdentityChange) -> bool {
        self.room_identity_snapshot_is_current()
            && self.room_info.reviewed_identities.contains(change)
    }

    pub(super) fn room_identity_command(
        &mut self,
        action: Option<(crate::api::IdentityChangeKind, String)>,
    ) {
        let Some(room) = self.selected_room_key() else {
            self.status = "Select a room to review identity changes.".into();
            return;
        };
        self.track_room_info(room.clone());
        let Some((kind, target)) = action else {
            let result = self
                .room_info
                .identity_action_result
                .as_ref()
                .is_some_and(|(key, _)| key == &room)
                .then(|| self.room_info.identity_action_result.take())
                .flatten()
                .map(|(_, result)| result);
            self.room_info.reviewed_identities.clear();
            self.room_info.identity_popup = Some(IdentityPopup {
                room,
                rows: Vec::new(),
                selected: None,
                commands_reviewed: false,
                result,
            });
            self.open_popup(PopupKind::RoomIdentity);
            return;
        };
        let change = self
            .room_info
            .reviewed_identities
            .iter()
            .find(|change| change.kind == kind && change.user_id == target)
            .cloned();
        self.start_room_identity_action(room, change);
    }

    fn start_room_identity_action(&mut self, room: RoomKey, change: Option<RoomIdentityChange>) {
        if self.room_info.identity_action_inflight {
            self.report_identity_action(
                &room,
                "An identity acknowledgement is already in progress.".to_owned(),
            );
            return;
        }
        let Some(change) = change.filter(|change| {
            self.room_identity_snapshot_is_current()
                && self
                    .room_identity_changes()
                    .is_some_and(|mut current| current.any(|entry| entry == change))
        }) else {
            let message = if self.mode == Mode::Popup(PopupKind::RoomIdentity) {
                "Review and select the current warning before acknowledging it."
            } else {
                "Run /identity to review the current warning before acknowledging it."
            };
            self.report_identity_action(&room, message.to_owned());
            return;
        };
        if self.bootstrap_tx.is_none() {
            return;
        }
        self.room_info.identity_action_inflight = true;
        self.report_identity_action(&room, "Acknowledging identity change…".to_owned());
        let client = self.client.clone();
        let account_id = room.account_id;
        self.spawn_bootstrap(async move {
            // Deliver an outcome even if the request task exits unexpectedly.
            let result = tokio::spawn(async move {
                client
                    .acknowledge_identity_change(account_id, &change)
                    .await
            })
            .await
            .unwrap_or_else(|_| {
                Err(ApiError::Request(
                    "identity request task stopped".to_owned(),
                ))
            });
            super::bootstrap::BootstrapOutcome::IdentityAcknowledged { room, result }
        });
    }

    pub(crate) fn discard_room_identity_popup_if_closed(&mut self) {
        if self.mode != Mode::Popup(PopupKind::RoomIdentity) {
            self.room_info.identity_popup = None;
        }
    }

    pub(crate) fn move_room_identity_selection(&mut self, delta: isize) {
        let Some(popup) = self.room_info.identity_popup.as_mut() else {
            return;
        };
        if !popup.rows.is_empty() {
            if !self.room_info.identity_action_inflight {
                popup.result = None;
            }
            popup.selected = Some(popup.selected.map_or_else(
                || if delta < 0 { popup.rows.len() - 1 } else { 0 },
                |current| {
                    current
                        .saturating_add_signed(delta)
                        .min(popup.rows.len() - 1)
                },
            ));
        }
    }

    pub(crate) fn submit_room_identity_selection(&mut self) {
        let Some(popup) = self
            .room_info
            .identity_popup
            .as_ref()
            .filter(|popup| self.selected_room_key().as_ref() == Some(&popup.room))
        else {
            return;
        };
        if let Some(change) = popup.selected.and_then(|index| popup.rows.get(index)) {
            self.start_room_identity_action(popup.room.clone(), Some(change.clone()));
        }
    }

    /// Settle the rows before drawing. Enter uses the exact fingerprint last
    /// presented for that row. A replacement or removed row loses selection.
    pub(crate) fn prepare_room_identity_popup(
        &mut self,
        width: usize,
        page: usize,
    ) -> Vec<Line<'static>> {
        use crate::api::IdentityChangeKind::{PinViolation, VerificationViolation};
        use ratatui::style::Modifier;

        let key = self.selected_room_key();
        let current = self.room_identity_snapshot_is_current();
        let changes = self
            .room_identity_changes()
            .map(|changes| changes.cloned().collect::<Vec<_>>());
        let Some(popup) = self
            .room_info
            .identity_popup
            .as_mut()
            .filter(|popup| key.as_ref() == Some(&popup.room))
        else {
            return vec![Line::from("Room changed. Reopen /identity.")];
        };
        let mut lines = Vec::new();
        if let Some(result) = &popup.result {
            lines.extend(wrap_styled_line(Line::from(result.clone()), width));
        }
        let status = match changes.as_deref() {
            None => Some("Room identity warnings are unavailable or still loading."),
            Some([]) => Some("No room identity changes need attention."),
            Some(_) if !current => Some("Refreshing warnings. Acknowledgements are paused."),
            Some(_) => None,
        };
        if let Some(status) = status {
            lines.extend(wrap_styled_line(Line::from(status), width));
        }

        let changes = changes.unwrap_or_default();
        // Keep the slash-command review on the first current snapshot for
        // this popup. A background redraw must not re-arm a typed command.
        if current && !popup.commands_reviewed {
            self.room_info.reviewed_identities.clone_from(&changes);
            popup.commands_reviewed = true;
        }
        if popup.rows != changes {
            let previous = popup.selected.and_then(|index| popup.rows.get(index));
            popup.selected = previous
                .and_then(|selected| changes.iter().position(|change| change == selected))
                .or_else(|| (popup.rows.is_empty() && !changes.is_empty()).then_some(0));
            popup.rows = changes;
        }

        for (index, change) in popup.rows.iter().enumerate() {
            let action = match change.kind {
                PinViolation => "Accept changed identity",
                VerificationViolation => "Accept changed identity and withdraw verification",
                _ => continue,
            };
            let selected = popup.selected == Some(index);
            let marker = if selected { "> " } else { "  " };
            let style = if selected {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let start = lines.len();
            lines.extend(wrap_styled_line(
                Line::styled(format!("{marker}{} — {action}", change.user_id), style),
                width,
            ));
            if selected {
                let end = lines.len();
                if start < self.popup_scroll || end > self.popup_scroll.saturating_add(page) {
                    self.popup_scroll = if start < self.popup_scroll {
                        start
                    } else {
                        end.saturating_sub(page).min(start)
                    };
                }
            }
        }
        lines
    }

    fn report_identity_action(&mut self, room: &RoomKey, message: String) {
        if let Some(popup) = self.room_info.identity_popup.as_mut().filter(|popup| {
            self.mode == Mode::Popup(PopupKind::RoomIdentity) && &popup.room == room
        }) {
            popup.result = Some(message);
            if !self.room_info.identity_action_inflight {
                popup.selected = None;
                self.popup_scroll = 0;
            }
        } else if self.selected_room_key().as_ref() == Some(room)
            && matches!(self.mode, Mode::Compose)
            && !self.is_mid_command()
        {
            self.status = message.into();
            self.pending_command_response = None;
        } else {
            self.room_info.identity_action_result = Some((room.clone(), message));
        }
    }

    pub(super) fn apply_room_identity_action(
        &mut self,
        room: RoomKey,
        result: Result<(), ApiError>,
    ) {
        self.room_info.identity_action_inflight = false;
        let selected = self.selected_room_key();
        if selected.as_ref() == Some(&room) {
            self.room_info.reviewed_identities.clear();
        }
        let message = match result {
            Ok(()) => "Identity change acknowledged.".to_owned(),
            Err(ApiError::Status {
                status: reqwest::StatusCode::CONFLICT,
                message,
            }) => {
                // The server currently uses the same error code for both conflicts.
                match message.as_str() {
                        "conflict: the account is not active or its crypto store is not ready" =>
                            "The account is inactive or its encryption state is still loading. Review the warning again once the account is ready.",
                        "conflict: the identity warning changed; refresh room info and review it again" =>
                            "The warning changed. Review the latest warning before retrying.",
                        _ => "Axon could not acknowledge this warning. Review the latest warning before retrying.",
                    }.to_owned()
            }
            Err(err) if err.is_service_unavailable() => {
                "Identity service unavailable. Review the warning and try again later.".to_owned()
            }
            Err(_) => {
                "Could not confirm acknowledgement. Review the latest warning before retrying."
                    .to_owned()
            }
        };
        self.report_identity_action(&room, message);
        // The acknowledgement is account-wide, so a different selected room
        // for the same account can also need its projection refreshed.
        if let Some(key) = selected.filter(|key| key.account_id == room.account_id) {
            self.track_room_info(key);
            if let Some(state) = self.room_info.state.as_mut() {
                state.info.refresh.retry_at = None;
                state.info.refresh.invalidate();
            }
            self.start_room_info_reads(Instant::now());
        }
    }

    pub(super) fn selected_room_key(&self) -> Option<RoomKey> {
        self.selected_room().map(RoomKey::from)
    }

    /// Room information for the room on screen, when it is the cached room.
    pub(crate) fn room_info_for_selected(&self) -> Option<&RoomInfoState> {
        let key = self.selected_room_key()?;
        self.room_info
            .state
            .as_ref()
            .filter(|state| state.key == key)
    }

    pub(crate) fn room_info_for_selected_mut(&mut self) -> Option<&mut RoomInfoState> {
        let key = self.selected_room_key()?;
        self.room_info
            .state
            .as_mut()
            .filter(|state| state.key == key)
    }

    /// The prompt is only live inside the room-info popup for the selected room.
    fn member_filter_prompt_is_live(&self) -> bool {
        self.room_info_popup_is_open() && self.member_filter_is_editing()
    }

    /// Stop taking keystrokes. The query stays, so the list stays narrowed.
    pub(crate) fn end_member_filter_prompt(&mut self) {
        if let Some(state) = self.room_info.state.as_mut() {
            state.member_filter_editing = false;
        }
    }

    fn edit_member_filter(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(state) = self.room_info_for_selected_mut() else {
            return;
        };
        let previous = state.member_filter.trim().to_owned();
        edit(&mut state.member_filter);
        if state.member_filter.trim() == previous {
            return;
        }

        // Disown the old query before its result can reach the event loop.
        // A new query gets its own first page, failure history and deadlines.
        state.members = Part::default();
        state.members.refresh.invalidate();
        state.member_appending = false;
        state.member_initial_page_laid_out = false;
        state.member_search_at = Some(Instant::now() + MEMBER_SEARCH_DEBOUNCE);
        state.member_retry = None;
        state.member_viewport.anchor = None;
        store_member_lines(state);
        if let Some(read) = self.room_info.reads.remove(&Source::Members) {
            read.abort();
        }
        self.clear_member_refresh();
        self.reveal_room_info_members = true;
    }

    pub(crate) fn saved_room_info_scroll(&self) -> usize {
        self.room_info_for_selected()
            .map_or(0, |state| state.member_viewport.scroll)
    }

    pub(crate) fn layout_room_info_members(
        &mut self,
        section_start: usize,
        height: usize,
        max_scroll: usize,
    ) {
        let desired = self.popup_scroll;
        let reveal = std::mem::take(&mut self.reveal_room_info_members);
        let Some(state) = self.room_info_for_selected_mut() else {
            self.popup_scroll = desired.min(max_scroll);
            return;
        };

        let moved_down = desired > state.member_viewport.scroll && !reveal;
        let scroll = if reveal {
            section_start
        } else if desired == state.member_viewport.scroll {
            state
                .restore_member_scroll(section_start)
                .unwrap_or(desired)
        } else {
            desired
        }
        .min(max_scroll);
        let rows_to_tail = state.remember_member_scroll(scroll, section_start, height);
        // A viewport that already fits the first page can ask for one more
        // without a keystroke. Subsequent requests require forward navigation.
        let ready = state.member_search_at.is_none()
            && !state.members.refresh.dirty
            && state.members.refresh.request.is_none()
            && state.members.failure.is_none();
        let first_layout = !state.member_initial_page_laid_out;
        state.member_initial_page_laid_out |= ready && state.members.value.is_some();
        let start_next = ready
            && rows_to_tail.is_some_and(|rows| {
                (first_layout && rows == 0) || (moved_down && rows <= MEMBER_PREFETCH_ROWS)
            })
            && state
                .members
                .value
                .as_ref()
                .is_some_and(|list| list.page.next_cursor.is_some());
        if start_next {
            state.member_appending = true;
            state.members.refresh.invalidate();
        }
        self.popup_scroll = scroll;
        if start_next {
            self.start_room_info_reads(Instant::now());
        }
    }

    /// Open the member filter prompt. Returns false when this popup is not
    /// showing the selected room, so the key is not swallowed.
    pub(crate) fn begin_member_filter(&mut self) -> bool {
        if !matches!(self.mode, Mode::Popup(PopupKind::RoomInfo)) {
            return false;
        }
        let Some(state) = self.room_info_for_selected_mut() else {
            self.end_member_filter_prompt();
            return false;
        };
        state.member_filter_editing = true;
        true
    }

    pub(crate) fn member_filter_is_editing(&self) -> bool {
        self.room_info_for_selected()
            .is_some_and(|state| state.member_filter_editing)
    }

    pub(crate) fn push_member_filter_char(&mut self, ch: char) {
        if self.member_filter_prompt_is_live() {
            self.edit_member_filter(|query| append_member_filter(query, std::iter::once(ch)));
        }
    }

    pub(crate) fn pop_member_filter_char(&mut self) {
        if self.member_filter_prompt_is_live() {
            self.edit_member_filter(|query| {
                query.pop();
            });
        }
    }

    /// Append pasted text while the room-info prompt is open.
    /// Returns false when it is not, so the caller can try another buffer.
    pub(crate) fn paste_member_filter(&mut self, text: &str) -> bool {
        if !self.member_filter_prompt_is_live() {
            self.end_member_filter_prompt();
            return false;
        }
        self.edit_member_filter(|query| append_member_filter(query, text.chars()));
        true
    }

    /// Leave the prompt and keep the current query.
    pub(crate) fn finish_member_filter_edit(&mut self) {
        if let Some(state) = self.room_info_for_selected_mut() {
            state.member_filter_editing = false;
            if state.member_filter.trim().is_empty() {
                state.member_filter.clear();
            }
        }
    }

    /// Drop the query and re-read the unfiltered roster.
    pub(crate) fn clear_member_filter(&mut self) {
        self.end_member_filter_prompt();
        self.edit_member_filter(String::clear);
    }

    pub(crate) fn prune_room_info(&mut self, key: &RoomKey) {
        if self
            .room_info
            .state
            .as_ref()
            .is_some_and(|state| &state.key == key)
        {
            self.room_info.abort_reads(false);
            self.room_info.state = None;
        }
    }
}

/// What the popup can say about one read.
enum View<'a, T> {
    Loaded(&'a T),
    Loading,
    Failed,
    Unsupported,
    NotRequested,
}

impl<T> View<'_, T> {
    fn pending_phrase(&self) -> &'static str {
        match self {
            View::Loaded(_) => "",
            View::Loading => "loading…",
            View::Failed => "unavailable (request failed)",
            View::Unsupported => "unavailable (this axon server does not provide it)",
            View::NotRequested => "not loaded",
        }
    }
}

fn view<'a, T>(
    state: Option<&'a RoomInfoState>,
    part: fn(&RoomInfoState) -> &Part<T>,
) -> View<'a, T> {
    let Some(state) = state else {
        return View::NotRequested;
    };
    let part = part(state);
    match &part.value {
        Some(value) => View::Loaded(value),
        None if part.failure == Some(ReadFailure::Unsupported) => View::Unsupported,
        None if part.failure.is_some() => View::Failed,
        None if part.refresh.request.is_some() => View::Loading,
        None => View::NotRequested,
    }
}

/// Wording for a snapshot that carries no content. `unknown` is never an
/// "unset": Axon simply has no cached tuple (ADR 0111).
fn confirmed_absent<T>(snapshot: &MetadataSnapshot<T>) -> bool {
    snapshot.status == SnapshotStatus::Unknown
        && snapshot.redacted != Some(true)
        && snapshot.absence_confirmed_at.is_some()
}

fn no_content_phrase<T>(snapshot: &MetadataSnapshot<T>) -> String {
    snapshot_gap_phrase(
        snapshot,
        "unknown (not cached)",
        "not set (confirmed absent by homeserver)",
    )
}

fn snapshot_gap_phrase<T>(snapshot: &MetadataSnapshot<T>, unknown: &str, absent: &str) -> String {
    if snapshot.redacted == Some(true) {
        return "redacted".to_owned();
    }
    let phrase = if confirmed_absent(snapshot) {
        absent
    } else {
        match snapshot.status {
            SnapshotStatus::Unknown => unknown,
            SnapshotStatus::Unavailable => "unavailable (content not retained)",
            SnapshotStatus::Invalid => "unavailable (malformed state)",
            SnapshotStatus::TooLarge => "unavailable (state too large)",
            SnapshotStatus::Unrecognized => "unavailable (unrecognized status)",
            SnapshotStatus::Available | SnapshotStatus::Partial => "unavailable",
        }
    };
    let mut result = phrase.to_owned();
    if snapshot.status == SnapshotStatus::Unknown {
        if let Some(refresh) = &snapshot.absence_check {
            result.push_str(&refresh_note(refresh));
        }
    }
    result
}

/// Refresh failures never replace a conclusive value. Only allowlisted labels
/// reach the terminal; an unknown category is still an unsuccessful refresh.
pub(super) fn refresh_note(refresh: &DetailRefreshDto) -> String {
    let mut notes = Vec::new();
    if let Some(failure) = &refresh.failure {
        let category = match failure.as_str() {
            "timeout" => "timed out",
            "server_error" => "server error",
            "rate_limited" => "rate limited",
            "transport" => "connection failed",
            "unauthorized" => "authentication failed",
            "invalid_response" => "invalid response",
            _ => "unrecognized error",
        };
        notes.push(format!("couldn't refresh: {category}"));
    }
    match refresh.state {
        DetailRefreshState::Queued => notes.push("refresh queued".to_owned()),
        DetailRefreshState::Running => notes.push("refreshing…".to_owned()),
        DetailRefreshState::Unrecognized => notes.push("unrecognized refresh state".to_owned()),
        DetailRefreshState::Idle => {}
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join("; "))
    }
}

/// Suffix for a line built from content the homeserver had already redacted:
/// room-version-protected fields survive, so the content is real but pruned.
fn redaction_note<T>(snapshot: &MetadataSnapshot<T>) -> &'static str {
    if snapshot.redacted == Some(true) {
        " (redacted; retained fields shown)"
    } else {
        ""
    }
}

fn withheld<T>(snapshot: &MetadataSnapshot<T>, path: &str) -> bool {
    snapshot.invalid_fields.iter().any(|field| field == path)
}

/// One optional scalar inside available content: its value, `unset` when the
/// event omitted it, or a marker when the server withheld a malformed value.
/// No Matrix default is substituted for a missing or withheld field.
fn scalar<T>(
    snapshot: &MetadataSnapshot<T>,
    path: &str,
    value: Option<String>,
    unset: &str,
) -> String {
    match value {
        Some(value) => value,
        None if withheld(snapshot, path) => "withheld (malformed)".to_owned(),
        None => unset.to_owned(),
    }
}

/// Like [`scalar`], for a snapshot whose only interesting field is one string.
fn single_field<T>(
    snapshot: &MetadataSnapshot<T>,
    path: &str,
    value: impl Fn(&T) -> Option<&String>,
) -> String {
    match &snapshot.content {
        Some(content) => format!(
            "{}{}",
            scalar(snapshot, path, value(content).cloned(), "not set"),
            redaction_note(snapshot)
        ),
        None => no_content_phrase(snapshot).to_owned(),
    }
}

pub(super) fn format_datetime(ts: i64, time_format: TimeFormat) -> String {
    let date = Local
        .timestamp_millis_opt(ts)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "----------".to_owned());
    format!("{date} {}", format_time(ts, time_format))
}

fn format_period_ms(ms: u64) -> String {
    const UNITS: [(u64, &str); 4] = [
        (86_400_000, "d"),
        (3_600_000, "h"),
        (60_000, "min"),
        (1000, "s"),
    ];
    UNITS
        .iter()
        .find(|(unit, _)| ms >= *unit && ms.is_multiple_of(*unit))
        .map(|(unit, label)| format!("{}{label}", ms / unit))
        .unwrap_or_else(|| format!("{ms}ms"))
}

fn alias_lines(room: &RoomDto, metadata: &View<'_, RoomMetadataDto>) -> Vec<String> {
    let summary_alias = room.canonical_alias.as_deref();
    let View::Loaded(metadata) = metadata else {
        return vec![
            format!(
                "Canonical alias: {}",
                summary_alias.unwrap_or("none in room summary")
            ),
            format!("Advertised aliases: {}", metadata.pending_phrase()),
        ];
    };
    let snapshot = &metadata.aliases;
    let Some(content) = &snapshot.content else {
        let phrase = no_content_phrase(snapshot);
        return vec![
            format!(
                "Canonical alias: {}",
                if confirmed_absent(snapshot) || snapshot.redacted == Some(true) {
                    phrase.as_str()
                } else {
                    summary_alias.unwrap_or(&phrase)
                }
            ),
            format!("Advertised aliases: {phrase}"),
        ];
    };
    let canonical = scalar(snapshot, "alias", content.alias.clone(), "none");
    let mut advertised = match &content.alt_aliases {
        Some(aliases) if !aliases.is_empty() => aliases.join(", "),
        Some(_) => "none".to_owned(),
        None if withheld(snapshot, "alt_aliases") => "withheld (malformed)".to_owned(),
        None => "none".to_owned(),
    };
    if withheld(snapshot, "alt_aliases[]") {
        advertised.push_str(" (some entries withheld)");
    }
    vec![
        format!("Canonical alias: {canonical}{}", redaction_note(snapshot)),
        format!("Advertised aliases: {advertised}"),
    ]
}

fn member_count_line(info: &View<'_, RoomInfoDto>, time_format: TimeFormat) -> String {
    let View::Loaded(info) = info else {
        return format!("Members: {}", info.pending_phrase());
    };
    match &info.member_counts {
        Some(Some(counts)) => format!(
            // `observed_at` is when the pair last changed locally, not a
            // confirmation time, so do not word it as freshness.
            "Members: {} joined, {} invited (last changed {})",
            counts.joined,
            counts.invited,
            format_datetime(counts.observed_at, time_format)
        ),
        // Null is "not observed yet", never zero.
        Some(None) => "Members: unknown (not yet observed)".to_owned(),
        // No field at all: this server will never observe one.
        None => "Members: unavailable (this axon server does not report member counts)".to_owned(),
    }
}

fn encryption_line(metadata: &RoomMetadataDto) -> String {
    let snapshot = &metadata.encryption;
    let Some(content) = &snapshot.content else {
        let phrase = snapshot_gap_phrase(
            snapshot,
            "no encryption state cached",
            "not encrypted (absence confirmed by homeserver)",
        );
        return format!("Encryption: {phrase}");
    };
    let mut line = format!(
        "Encryption: {}",
        scalar(
            snapshot,
            "algorithm",
            content.algorithm.clone(),
            "algorithm not set"
        )
    );
    let mut rotation = Vec::new();
    if let Some(ms) = content.rotation_period_ms {
        rotation.push(format_period_ms(ms));
    }
    if let Some(messages) = content.rotation_period_msgs {
        rotation.push(format!("{messages} messages"));
    }
    if !rotation.is_empty() {
        line.push_str(&format!("; key rotation every {}", rotation.join(" or ")));
    }
    if withheld(snapshot, "rotation_period_ms") || withheld(snapshot, "rotation_period_msgs") {
        line.push_str(" (some rotation settings withheld)");
    }
    line.push_str(redaction_note(snapshot));
    line
}

fn join_rule_line(
    snapshot: &MetadataSnapshot<RoomJoinRulesContent>,
    account_id: uuid::Uuid,
    rooms: &[RoomDto],
) -> String {
    let Some(content) = &snapshot.content else {
        return format!("Join rule: {}", no_content_phrase(snapshot));
    };
    let mut line = format!(
        "Join rule: {}",
        scalar(snapshot, "join_rule", content.join_rule.clone(), "not set")
    );
    let mut conditions: Vec<String> = content
        .allow
        .iter()
        .flatten()
        .map(|condition| match &condition.room_id {
            Some(room_id) if condition.condition_type == "m.room_membership" => {
                let label = rooms
                    .iter()
                    .find(|room| room.account_id == account_id && room.room_id == *room_id)
                    .and_then(|room| room.canonical_alias.as_deref())
                    .filter(|alias| !alias.trim().is_empty())
                    .unwrap_or(room_id);
                format!("members of {label}")
            }
            _ => condition.condition_type.clone(),
        })
        .collect();
    if withheld(snapshot, "allow") || withheld(snapshot, "allow[]") {
        conditions.push("some conditions withheld".to_owned());
    }
    if !conditions.is_empty() {
        line.push_str(&format!(" ({})", conditions.join("; ")));
    }
    line.push_str(redaction_note(snapshot));
    line
}

fn creation_lines(
    snapshot: &MetadataSnapshot<RoomCreationContent>,
    time_format: TimeFormat,
) -> Vec<String> {
    let Some(content) = &snapshot.content else {
        let phrase = no_content_phrase(snapshot);
        return vec![
            format!("Room type: {phrase}"),
            format!("Room version: {phrase}"),
            format!("Creator: {phrase}"),
        ];
    };
    // Versions that drop `creator` from the content identify the creator as
    // the create event's sender.
    let creator = content.creator.clone().or_else(|| snapshot.sender.clone());
    let mut creator_line = format!(
        "Creator: {}",
        scalar(snapshot, "creator", creator, "not recorded")
    );
    match content.additional_creators.as_deref() {
        Some(others) if !others.is_empty() => {
            creator_line.push_str(&format!("; additional creators: {}", others.join(", ")));
        }
        _ => {}
    }
    if withheld(snapshot, "additional_creators") || withheld(snapshot, "additional_creators[]") {
        creator_line.push_str(" (some creators withheld)");
    }
    let federation = match content.federate {
        Some(true) => "enabled".to_owned(),
        Some(false) => "disabled".to_owned(),
        None => scalar(snapshot, "m.federate", None, "not specified"),
    };
    let mut lines = vec![
        format!(
            "Room type: {}{}",
            scalar(
                snapshot,
                "type",
                content.room_type.clone(),
                "none (ordinary room)"
            ),
            redaction_note(snapshot)
        ),
        format!(
            "Room version: {}",
            scalar(
                snapshot,
                "room_version",
                content.room_version.clone(),
                "not specified"
            )
        ),
        creator_line,
    ];
    if let Some(ts) = snapshot.origin_ts {
        lines.push(format!("Created: {}", format_datetime(ts, time_format)));
    }
    lines.push(format!("Federation: {federation}"));
    lines
}

fn upgrade_lines(
    creation: Option<&MetadataSnapshot<RoomCreationContent>>,
    upgrade: &View<'_, RoomUpgradeDto>,
) -> Vec<String> {
    let loaded = match upgrade {
        View::Loaded(upgrade) => Some(*upgrade),
        _ => None,
    };
    let predecessor = creation
        .and_then(|snapshot| snapshot.content.as_ref())
        .and_then(|content| content.predecessor.as_ref())
        .map(|predecessor| predecessor.room_id.clone())
        .or_else(|| loaded.and_then(|upgrade| upgrade.upgraded_from.clone()));
    let predecessor = match (predecessor, creation) {
        (Some(room_id), _) => room_id,
        (None, Some(snapshot)) if snapshot.content.is_some() => {
            scalar(snapshot, "predecessor", None, "none")
        }
        (None, Some(snapshot)) => no_content_phrase(snapshot).to_owned(),
        // `/upgrade` cannot tell "no predecessor" from "none cached" either.
        (None, None) if loaded.is_some() => "none known".to_owned(),
        (None, None) => upgrade.pending_phrase().to_owned(),
    };
    let successor = match loaded {
        Some(upgrade) => upgrade
            .tombstoned_to
            .clone()
            // The read cannot tell "no tombstone" from "none cached".
            .unwrap_or_else(|| "none known".to_owned()),
        None => upgrade.pending_phrase().to_owned(),
    };
    vec![
        format!("Upgraded from: {predecessor}"),
        format!("Replaced by: {successor}"),
    ]
}

fn level(
    snapshot: &MetadataSnapshot<RoomPowerLevelsContent>,
    path: &str,
    value: Option<i64>,
) -> String {
    format!(
        "{path} {}",
        scalar(
            snapshot,
            path,
            value.map(|value| value.to_string()),
            "unset"
        )
    )
}

fn level_map_lines(
    snapshot: &MetadataSnapshot<RoomPowerLevelsContent>,
    label: &str,
    path: &str,
    map: Option<&std::collections::BTreeMap<String, i64>>,
) -> Vec<String> {
    let entry_withheld = withheld(snapshot, &format!("{path}.*"));
    let note = if entry_withheld {
        " (some entries withheld)"
    } else {
        ""
    };
    match map {
        Some(map) if !map.is_empty() => std::iter::once(format!("  {label}:{note}"))
            .chain(map.iter().map(|(key, value)| format!("    {key}  {value}")))
            .collect(),
        Some(_) => vec![format!("  {label}: none configured{note}")],
        None if withheld(snapshot, path) => vec![format!("  {label}: withheld (malformed)")],
        None => vec![format!("  {label}: none configured")],
    }
}

fn power_level_lines(metadata: &RoomMetadataDto) -> Vec<String> {
    let snapshot = &metadata.power_levels;
    // Stored values only: defaults and room-version rules are not applied, so
    // these must not be read as who may do what.
    let heading = "Power levels (configured values, not resolved permissions)";
    let Some(content) = &snapshot.content else {
        return vec![format!("{heading}: {}", no_content_phrase(snapshot))];
    };
    let mut lines = vec![
        format!("{heading}:{}", redaction_note(snapshot)),
        format!(
            "  {}, {}, {}, {}",
            level(snapshot, "ban", content.ban),
            level(snapshot, "kick", content.kick),
            level(snapshot, "invite", content.invite),
            level(snapshot, "redact", content.redact)
        ),
        format!(
            "  {}, {}, {}",
            level(snapshot, "events_default", content.events_default),
            level(snapshot, "state_default", content.state_default),
            level(snapshot, "users_default", content.users_default)
        ),
    ];
    let room_notification = content
        .notifications
        .as_ref()
        .and_then(|levels| levels.room);
    if room_notification.is_some() || withheld(snapshot, "notifications.room") {
        lines.push(format!(
            "  {}",
            level(snapshot, "notifications.room", room_notification)
        ));
    }
    lines.extend(level_map_lines(
        snapshot,
        "Users",
        "users",
        content.users.as_ref(),
    ));
    lines.extend(level_map_lines(
        snapshot,
        "Event overrides",
        "events",
        content.events.as_ref(),
    ));
    // From room version 12 creators outrank every level and cannot appear in
    // `users` (#324); without this an empty map reads as "nobody is an admin".
    let privileged_creators = metadata
        .creation
        .content
        .as_ref()
        .and_then(|creation| creation.room_version.as_deref())
        .and_then(|version| version.parse::<u32>().ok())
        .is_some_and(|version| version >= 12);
    if privileged_creators {
        lines.push(
            "  Room version 12+: creators outrank these levels and are not listed under Users."
                .to_owned(),
        );
    }
    lines
}

fn server_acl_lines(metadata: &RoomMetadataDto) -> Vec<String> {
    let snapshot = &metadata.server_acl;
    // An empty idle check adds no information to unknown state. Show an
    // actual snapshot, confirmation, active check, or refresh failure.
    if snapshot.status == SnapshotStatus::Unknown
        && snapshot.redacted != Some(true)
        && snapshot.absence_confirmed_at.is_none()
        && !snapshot
            .absence_check
            .as_ref()
            .is_some_and(|check| check.state != DetailRefreshState::Idle || check.failure.is_some())
    {
        return Vec::new();
    }
    let Some(content) = &snapshot.content else {
        return vec![format!("Server ACL: {}", no_content_phrase(snapshot))];
    };
    let count = |path: &str, list: Option<&Vec<String>>| match list {
        Some(list) if withheld(snapshot, &format!("{path}[]")) => {
            format!("{} (some entries withheld)", list.len())
        }
        Some(list) => list.len().to_string(),
        None => scalar(snapshot, path, None, "unset"),
    };
    let ip_literals = match content.allow_ip_literals {
        Some(true) => "allowed".to_owned(),
        Some(false) => "denied".to_owned(),
        None => scalar(snapshot, "allow_ip_literals", None, "not specified"),
    };
    vec![format!(
        "Server ACL: allow {}, deny {}, IP literals {ip_literals}{}",
        count("allow", content.allow.as_ref()),
        count("deny", content.deny.as_ref()),
        redaction_note(snapshot)
    )]
}

fn homeserver_detail_line<T>(
    label: &str,
    detail: &HomeserverDetailDto<T>,
    value: Option<String>,
    time_format: TimeFormat,
    now_ms: i64,
) -> String {
    let value = match detail.status {
        HomeserverDetailStatus::Available | HomeserverDetailStatus::Partial => {
            value.unwrap_or_else(|| "unavailable (value not supplied)".to_owned())
        }
        HomeserverDetailStatus::Unknown => "unknown (not yet acquired or not eligible)".to_owned(),
        HomeserverDetailStatus::TooLarge => "unavailable (answer too large)".to_owned(),
        HomeserverDetailStatus::Forbidden => "unavailable (homeserver refused access)".to_owned(),
        HomeserverDetailStatus::NotFound => "unavailable (not found on homeserver)".to_owned(),
        HomeserverDetailStatus::Unsupported => {
            "unavailable (homeserver does not support this read)".to_owned()
        }
        HomeserverDetailStatus::Unrecognized => "unavailable (unrecognized status)".to_owned(),
    };
    let mut line = format!("{label}: {value}");
    if detail.status == HomeserverDetailStatus::Partial {
        line.push_str(" (some entries withheld)");
    }
    if let Some(fetched_at) = detail.fetched_at {
        line.push_str(&format!(
            " (last answered {})",
            format_datetime(fetched_at, time_format)
        ));
    }
    if detail.expires_at.is_some_and(|at| at <= now_ms) {
        line.push_str(" (may be out of date)");
    }
    line.push_str(&refresh_note(&detail.refresh));
    if let Some(at) = detail.refresh.next_attempt_at.filter(|at| *at > now_ms) {
        line.push_str(&format!(
            " (retry no earlier than {})",
            format_datetime(at, time_format)
        ));
    }
    line
}

fn homeserver_lines(
    details: &View<'_, RoomHomeserverDetailsDto>,
    time_format: TimeFormat,
) -> Vec<String> {
    const ALIASES: &str = "Aliases on your homeserver";
    const DIRECTORY: &str = "Directory publication on your homeserver";
    let View::Loaded(details) = details else {
        return [ALIASES, DIRECTORY]
            .map(|label| format!("{label}: {}", details.pending_phrase()))
            .to_vec();
    };
    let aliases = details
        .local_aliases
        .content
        .aliases
        .as_ref()
        .map(|aliases| {
            if aliases.is_empty() {
                "none".to_owned()
            } else {
                aliases.join(", ")
            }
        });
    let visibility = details
        .directory_visibility
        .content
        .visibility
        .map(|visibility| match visibility {
            DirectoryVisibility::Public => "public".to_owned(),
            DirectoryVisibility::Private => "private".to_owned(),
            DirectoryVisibility::Unrecognized => "unrecognized visibility".to_owned(),
        });
    let now_ms = chrono::Utc::now().timestamp_millis();
    vec![
        homeserver_detail_line(
            ALIASES,
            &details.local_aliases,
            aliases,
            time_format,
            now_ms,
        ),
        homeserver_detail_line(
            DIRECTORY,
            &details.directory_visibility,
            visibility,
            time_format,
            now_ms,
        ),
    ]
}

/// The lines `/whereami` adds below the room summary: everything read from
/// `/metadata`, `/info`, and `/upgrade`. The member projection is
/// [`render_member_section`]; a failed refresh is flagged by
/// [`refresh_failed_with_stale_data`] after both sections.
pub(crate) fn detail_lines(
    room: &RoomDto,
    state: Option<&RoomInfoState>,
    time_format: TimeFormat,
    rooms: &[RoomDto],
) -> Vec<String> {
    // The cache holds one room; ignore it if the selection has moved on.
    let state = state.filter(|state| state.key == RoomKey::from(room));
    let metadata = view(state, |state| &state.metadata);
    let info = view(state, |state| &state.info);
    let upgrade = view(state, |state| &state.upgrade);

    let mut lines = alias_lines(room, &metadata);
    lines.extend(homeserver_lines(
        &view(state, |state| &state.homeserver),
        time_format,
    ));
    lines.push(member_count_line(&info, time_format));
    match &metadata {
        View::Loaded(metadata) => {
            lines.push(encryption_line(metadata));
            lines.push(join_rule_line(&metadata.join_rules, room.account_id, rooms));
            lines.push(format!(
                "History visibility: {}",
                single_field(
                    &metadata.history_visibility,
                    "history_visibility",
                    |content| { content.history_visibility.as_ref() }
                )
            ));
            lines.push(format!(
                "Guest access: {}",
                single_field(&metadata.guest_access, "guest_access", |content| {
                    content.guest_access.as_ref()
                })
            ));
            lines.extend(creation_lines(&metadata.creation, time_format));
            lines.extend(upgrade_lines(Some(&metadata.creation), &upgrade));
            lines.extend(server_acl_lines(metadata));
            lines.push(String::new());
            lines.extend(power_level_lines(metadata));
        }
        pending => {
            lines.push(format!(
                "Encryption, access, and room details: {}",
                pending.pending_phrase()
            ));
            lines.extend(upgrade_lines(None, &upgrade));
        }
    }
    lines
}

fn part_holds_stale<T>(part: &Part<T>) -> bool {
    part.failure.is_some() && part.value.is_some()
}

/// A later read failed after an earlier one had data. The popup keeps that
/// data and says it may be out of date. `state` is already the room on screen.
pub(crate) fn refresh_failed_with_stale_data(state: Option<&RoomInfoState>) -> bool {
    let Some(state) = state else {
        return false;
    };
    part_holds_stale(&state.homeserver)
        || part_holds_stale(&state.metadata)
        || part_holds_stale(&state.info)
        || part_holds_stale(&state.upgrade)
        || part_holds_stale(&state.members)
}

fn store_member_lines(state: &mut RoomInfoState) {
    (state.member_lines, state.member_line_starts) = render_member_section(state);
    state.member_rows = None;
}

/// Keep control characters out of the prompt and stop at the cap.
fn append_member_filter(query: &mut String, chars: impl IntoIterator<Item = char>) {
    let remaining = MEMBER_FILTER_MAX_CHARS.saturating_sub(query.chars().count());
    query.extend(
        chars
            .into_iter()
            .filter(|ch| !ch.is_control())
            .take(remaining),
    );
}

/// Unicode lowercase, then Latin accents folded to their base letter, so
/// "ärger" matches "Ärger" and "jose" matches "José".
/// Combining marks produced by lowercase (Turkish İ) are dropped.
pub(super) fn fold_match_key(value: &str) -> String {
    let mut folded = String::new();
    for ch in value.chars().flat_map(char::to_lowercase) {
        if is_combining_mark(ch) {
            continue;
        }
        push_folded_letter(&mut folded, ch);
    }
    folded
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036f}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{20d0}'..='\u{20ff}'
            | '\u{fe20}'..='\u{fe2f}'
    )
}

fn push_folded_letter(out: &mut String, ch: char) {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
        'æ' => out.push_str("ae"),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => out.push('c'),
        'ď' | 'đ' | 'ð' => out.push('d'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => out.push('e'),
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => out.push('g'),
        'ĥ' | 'ħ' => out.push('h'),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => out.push('i'),
        'ĵ' => out.push('j'),
        'ķ' => out.push('k'),
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => out.push('l'),
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŋ' => out.push('n'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ŏ' | 'ő' | 'ø' => out.push('o'),
        'œ' => out.push_str("oe"),
        'ŕ' | 'ŗ' | 'ř' => out.push('r'),
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => out.push('s'),
        'ß' => out.push_str("ss"),
        'ţ' | 'ť' | 'ŧ' | 'ț' => out.push('t'),
        'þ' => out.push_str("th"),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => out.push('u'),
        'ŵ' => out.push('w'),
        'ý' | 'ÿ' | 'ŷ' => out.push('y'),
        'ź' | 'ż' | 'ž' => out.push('z'),
        other => out.push(other),
    }
}

/// Values that report a gap in what Axon knows rather than room data.
const GAP_PREFIXES: [&str; 8] = [
    "unknown",
    "unavailable",
    "loading",
    "not loaded",
    "no encryption state cached",
    "none known",
    "withheld",
    "redacted",
];

/// Summary rows whose values come from the room itself (a topic may well
/// begin "unavailable …"), so they are never dimmed as gaps.
const SUMMARY_LABELS: [&str; 9] = [
    "Name",
    "DM name",
    "Matrix ID",
    "Account ID",
    "Your Matrix ID",
    "Topic",
    "Avatar",
    "Last activity",
    "Last event",
];

/// Room state is written by other people. Keep control characters out of the
/// terminal and off the row count: whitespace ones become a space, the rest
/// a visible replacement.
fn printable(line: String) -> String {
    if !line.contains(char::is_control) {
        return line;
    }
    line.chars()
        .map(|ch| match ch {
            '\n' | '\r' | '\t' => ' ',
            ch if ch.is_control() => char::REPLACEMENT_CHARACTER,
            ch => ch,
        })
        .collect()
}

/// Colour one popup line: the field name in the heading colour, and a value
/// that only reports a gap dimmed, so real data stands out from both.
///
/// Only unindented `Label: value` rows and `Heading:` rows are split. Indented
/// rows are list entries whose text (a display name, say) may itself contain
/// a colon.
pub(crate) fn styled_line(line: String, colors: &ColorScheme) -> Line<'static> {
    let line = printable(line);
    let label_style = Style::default().fg(colors.selected_room);
    if line.starts_with(' ') {
        return Line::from(line);
    }
    let Some((label, value)) = line.split_once(": ") else {
        return match line.ends_with(':') {
            true => Line::from(Span::styled(line, label_style)),
            false => Line::from(line),
        };
    };
    let is_gap =
        !SUMMARY_LABELS.contains(&label) && GAP_PREFIXES.iter().any(|gap| value.starts_with(gap));
    let value_style = match is_gap {
        true => Style::default().fg(colors.input_hint),
        false => Style::default(),
    };
    Line::from(vec![
        Span::styled(format!("{label}: "), label_style),
        Span::styled(value.to_owned(), value_style),
    ])
}

/// Break one styled line into rows no wider than `width`, at a space where
/// the row has one and mid-word otherwise. Continuation rows hang two columns
/// inside the line's own indent, so a wrapped entry reads as one entry.
///
/// The popup pages by row, so a long list left as one logical line would be
/// skipped whole by a single Down, and its tail could never be scrolled into
/// view once it wrapped past the popup's height.
pub(crate) fn wrap_styled_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let cells: Vec<(char, Style)> = line
        .spans
        .iter()
        .flat_map(|span| span.content.chars().map(|ch| (ch, span.style)))
        .collect();
    let cell_width = |cells: &[(char, Style)]| -> usize {
        cells.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum()
    };
    let indent = cells.iter().take_while(|(ch, _)| *ch == ' ').count();
    // No hanging indent once it would leave nothing to write in.
    let hang = match indent + 2 < width {
        true => indent + 2,
        false => 0,
    };
    let hanging_row = || vec![(' ', Style::default()); hang];

    let mut rows: Vec<Vec<(char, Style)>> = Vec::new();
    let mut row: Vec<(char, Style)> = Vec::new();
    // The width of `row`, kept as it grows: summing the row again for every
    // character made long lines quadratic, and a roster has thousands (#1444).
    let mut row_width = 0;
    // Cells before this index are indentation, never a place to break.
    let mut text_start = indent;
    for (ch, style) in cells {
        let ch_width = ch.width().unwrap_or(0);
        if row.len() > text_start && row_width + ch_width > width {
            let mut next = hanging_row();
            let mut next_width = hang;
            // Carry the unfinished word down, unless it would not fit there
            // either; the space that overflowed is the break itself.
            let word_start = row[text_start..]
                .iter()
                .rposition(|(cell, _)| *cell == ' ')
                .map(|space| text_start + space + 1)
                .filter(|start| ch != ' ' && hang + cell_width(&row[*start..]) + ch_width <= width);
            if let Some(start) = word_start {
                let word = row.split_off(start);
                next_width += cell_width(&word);
                next.extend(word);
            }
            rows.push(std::mem::replace(&mut row, next));
            row_width = next_width;
            text_start = hang;
            if ch == ' ' {
                continue;
            }
        }
        row.push((ch, style));
        row_width += ch_width;
    }
    rows.push(row);
    rows.into_iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (ch, style) in row {
                match spans.last_mut() {
                    Some(span) if span.style == style => span.content.to_mut().push(ch),
                    _ => spans.push(Span::styled(ch.to_string(), style)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::api::AxonClient;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::api::{
        LiveFrame, MemberPower, MemberRoles, RoomInfoDto, RoomMemberCountsDto, RoomMemberPage,
        RoomMemberSnapshot, RoomMetadataDto, RoomPageMember, RoomPredecessorContent,
        RoomUpgradeDto,
    };
    use crate::app::{Mode, PopupKind, RoomFilter};
    use crate::config::{KeyBinding, TuiConfig};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Rect;
    use serde_json::json;
    use uuid::Uuid;

    fn room() -> RoomDto {
        RoomDto {
            account_id: Uuid::nil(),
            account_user_id: Some("@me:example.com".to_owned()),
            room_id: "!room:example.com".to_owned(),
            name: Some("Ops".to_owned()),
            topic: None,
            avatar_url: None,
            display_name: None,
            canonical_alias: Some("#summary:example.com".to_owned()),
            room_type: None,
            last_activity_ts: 0,
            last_event_id: None,
            notification_count: 0,
            highlight_count: 0,
            tags: Vec::new(),
            is_direct: false,
        }
    }

    fn key() -> RoomKey {
        RoomKey::from(&room())
    }

    fn app() -> App {
        // A closed port: any request a test does spawn fails fast instead of
        // reaching a developer's local axon.
        let mut app = App::new(
            AxonClient::new("http://127.0.0.1:1".to_owned(), None),
            None,
            TuiConfig::test_default(),
            ratatui_image::picker::Picker::halfblocks(),
        );
        app.rooms.rooms = vec![room()];
        app.rooms.selected = Some(0);
        app
    }

    fn loaded(
        metadata: Option<RoomMetadataDto>,
        info: Option<RoomInfoDto>,
        upgrade: Option<RoomUpgradeDto>,
    ) -> RoomInfoState {
        RoomInfoState {
            key: key(),
            metadata: Part {
                value: metadata,
                failure: None,
                refresh: ReadState::default(),
            },
            info: Part {
                value: info,
                failure: None,
                refresh: ReadState::default(),
            },
            upgrade: Part {
                value: upgrade,
                failure: None,
                refresh: ReadState::default(),
            },
            members: Part::default(),
            homeserver: Part::default(),
            member_search_at: None,
            member_retry: None,
            member_appending: false,
            member_initial_page_laid_out: false,
            member_time_format: TimeFormat::H24,
            member_lines: Vec::new(),
            member_line_starts: Vec::new(),
            member_rows: None,
            member_filter: String::new(),
            member_filter_editing: false,
            member_viewport: MemberViewport::default(),
        }
    }

    /// A snapshot as the server serializes it, including the fields this
    /// client does not read.
    fn snapshot(status: &str, content: serde_json::Value) -> serde_json::Value {
        json!({
            "status": status,
            "event_id": "$state:example.com",
            "sender": "@founder:example.com",
            "origin_ts": 1_700_000_000_000_i64,
            "redacted": null,
            "redaction_event_id": null,
            "invalid_fields": [],
            "content": content,
        })
    }

    fn unknown() -> serde_json::Value {
        json!({
            "status": "unknown", "event_id": null, "sender": null, "origin_ts": null,
            "redacted": null, "redaction_event_id": null, "invalid_fields": [], "content": null,
        })
    }

    fn full_metadata() -> RoomMetadataDto {
        serde_json::from_value(json!({
            "aliases": snapshot("available", json!({
                "alias": "#ops:example.com",
                "alt_aliases": ["#operations:example.com", "#ops:other.example"],
            })),
            "creation": snapshot("available", json!({
                "creator": null, "additional_creators": null, "room_version": "11",
                "federate": false, "room_type": "m.space",
                "predecessor": { "room_id": "!old:example.com", "event_id": null },
            })),
            "join_rules": snapshot("available", json!({
                "join_rule": "restricted",
                "allow": [
                    { "type": "m.room_membership", "room_id": "!space:example.com" },
                    { "type": "org.example.custom", "room_id": null },
                ],
            })),
            "encryption": snapshot("available", json!({
                "algorithm": "m.megolm.v1.aes-sha2",
                "rotation_period_ms": 604_800_000_u64,
                "rotation_period_msgs": 100,
            })),
            "power_levels": snapshot("available", json!({
                "ban": 50, "invite": 0, "kick": 50, "redact": null,
                "events_default": 0, "state_default": 50, "users_default": 0,
                "users": { "@admin:example.com": 100, "@mod:example.com": 50 },
                "events": { "m.room.name": 50 },
                "notifications": { "room": 50 },
            })),
            "server_acl": snapshot("available", json!({
                "allow_ip_literals": false, "allow": ["*"], "deny": ["bad.example", "worse.example"],
            })),
            "history_visibility": snapshot("available", json!({ "history_visibility": "shared" })),
            "guest_access": snapshot("available", json!({ "guest_access": "forbidden" })),
        }))
        .expect("the server's metadata shape must decode")
    }

    fn all_unknown() -> RoomMetadataDto {
        serde_json::from_value(json!({
            "aliases": unknown(), "creation": unknown(), "join_rules": unknown(),
            "encryption": unknown(), "power_levels": unknown(), "server_acl": unknown(),
            "history_visibility": unknown(), "guest_access": unknown(),
        }))
        .expect("unknown snapshots must decode")
    }

    fn lines(state: &RoomInfoState) -> Vec<String> {
        detail_lines(&room(), Some(state), TimeFormat::H24, &[])
    }

    fn line<'a>(lines: &'a [String], prefix: &str) -> &'a str {
        lines
            .iter()
            .find(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no line starting {prefix:?} in {lines:#?}"))
    }

    #[test]
    fn restricted_join_conditions_use_same_account_aliases_and_follow_changes() {
        let mut app = app();
        app.room_info.state = Some(loaded(Some(full_metadata()), None, None));
        let mut parent = room();
        parent.room_id = "!space:example.com".to_owned();
        parent.name = Some("A friendly space name".to_owned());
        parent.canonical_alias = Some("#access:example.com".to_owned());
        let mut foreign = parent.clone();
        foreign.account_id = Uuid::new_v4();
        foreign.canonical_alias = Some("#other-account:example.com".to_owned());
        // The other account's row comes first, and the parent need not be
        // visible under the current room filter to supply its alias.
        app.rooms.rooms.extend([foreign, parent]);
        app.room_filter = RoomFilter::Name("ops".to_owned());
        assert_eq!(app.visible_room_indices(), vec![0]);
        let rendered = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&rendered, "Join rule:"),
            "Join rule: restricted (members of #access:example.com; org.example.custom)"
        );

        app.handle_live_frame(LiveFrame::Timeline(Box::new(serde_json::from_value(json!({
            "account_id": Uuid::nil(), "room_id": "!space:example.com", "event_id": "$alias:example.com",
            "sender": "@me:example.com", "type": "m.room.canonical_alias", "state_key": "",
            "arrival_order": 1, "origin_ts": 1, "redacted": false,
            "content": {"alias": "#renamed:example.com"}
        })).unwrap())));
        let rendered = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&rendered, "Join rule:"),
            "Join rule: restricted (members of #renamed:example.com; org.example.custom)"
        );
        app.handle_live_frame(LiveFrame::Timeline(Box::new(serde_json::from_value(json!({
            "account_id": Uuid::nil(), "room_id": "!space:example.com", "event_id": "$remove-alias:example.com",
            "sender": "@me:example.com", "type": "m.room.canonical_alias", "state_key": "",
            "arrival_order": 2, "origin_ts": 2, "redacted": false, "content": {}
        })).unwrap())));
        let rendered = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&rendered, "Join rule:"),
            "Join rule: restricted (members of !space:example.com; org.example.custom)"
        );
    }

    #[test]
    fn restricted_join_conditions_keep_ids_when_the_alias_is_missing_or_blank() {
        let mut app = app();
        app.room_info.state = Some(loaded(Some(full_metadata()), None, None));
        let mut parent = room();
        parent.room_id = "!space:example.com".to_owned();
        app.rooms.rooms.push(parent);
        for alias in [None, Some(""), Some(" \t")] {
            app.rooms.rooms.last_mut().unwrap().canonical_alias = alias.map(str::to_owned);
            let rendered = crate::ui::popup_room_info_lines(&app);
            assert_eq!(
                line(&rendered, "Join rule:"),
                "Join rule: restricted (members of !space:example.com; org.example.custom)"
            );
        }
        // A canonical alias known only to a different account is not used.
        let parent = app.rooms.rooms.last_mut().unwrap();
        parent.account_id = Uuid::new_v4();
        parent.canonical_alias = Some("#foreign:example.com".to_owned());
        let rendered = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&rendered, "Join rule:"),
            "Join rule: restricted (members of !space:example.com; org.example.custom)"
        );
    }

    #[test]
    fn available_metadata_renders_every_detail() {
        let state = loaded(
            Some(full_metadata()),
            Some(RoomInfoDto {
                identity_changes: None,
                member_counts: Some(Some(RoomMemberCountsDto {
                    joined: 412,
                    invited: 3,
                    observed_at: 1_700_000_000_000,
                })),
            }),
            Some(RoomUpgradeDto {
                tombstoned_to: Some("!new:example.com".to_owned()),
                upgraded_from: None,
            }),
        );
        let lines = lines(&state);

        assert_eq!(
            line(&lines, "Canonical alias:"),
            "Canonical alias: #ops:example.com"
        );
        assert_eq!(
            line(&lines, "Advertised aliases:"),
            "Advertised aliases: #operations:example.com, #ops:other.example"
        );
        assert!(
            line(&lines, "Members:").starts_with("Members: 412 joined, 3 invited (last changed ")
        );
        assert_eq!(
            line(&lines, "Encryption:"),
            "Encryption: m.megolm.v1.aes-sha2; key rotation every 7d or 100 messages"
        );
        assert_eq!(
            line(&lines, "Join rule:"),
            "Join rule: restricted (members of !space:example.com; org.example.custom)"
        );
        assert_eq!(
            line(&lines, "History visibility:"),
            "History visibility: shared"
        );
        assert_eq!(line(&lines, "Guest access:"), "Guest access: forbidden");
        assert_eq!(line(&lines, "Room type:"), "Room type: m.space");
        assert_eq!(line(&lines, "Room version:"), "Room version: 11");
        // The content omits `creator`, so the create event's sender stands in.
        assert_eq!(line(&lines, "Creator:"), "Creator: @founder:example.com");
        assert!(line(&lines, "Created:").starts_with("Created: "));
        assert_eq!(line(&lines, "Federation:"), "Federation: disabled");
        assert_eq!(
            line(&lines, "Upgraded from:"),
            "Upgraded from: !old:example.com"
        );
        assert_eq!(
            line(&lines, "Replaced by:"),
            "Replaced by: !new:example.com"
        );
        assert_eq!(
            line(&lines, "Server ACL:"),
            "Server ACL: allow 1, deny 2, IP literals denied"
        );
        assert_eq!(
            line(&lines, "Power levels"),
            "Power levels (configured values, not resolved permissions):"
        );
        assert!(lines.contains(&"  ban 50, kick 50, invite 0, redact unset".to_owned()));
        assert!(lines.contains(&"  notifications.room 50".to_owned()));
        assert!(lines.contains(&"    @admin:example.com  100".to_owned()));
        assert!(lines.contains(&"    m.room.name  50".to_owned()));
        assert!(!lines.iter().any(|line| line.contains("Room version 12+")));
    }

    #[test]
    fn unknown_snapshots_never_read_as_unset() {
        let state = loaded(
            Some(all_unknown()),
            Some(RoomInfoDto {
                identity_changes: None,
                member_counts: Some(None),
            }),
            Some(RoomUpgradeDto::default()),
        );
        let lines = lines(&state);
        let text = lines.join("\n");

        // The summary alias still shows; the advertised list is unknown, not empty.
        assert_eq!(
            line(&lines, "Canonical alias:"),
            "Canonical alias: #summary:example.com"
        );
        assert_eq!(
            line(&lines, "Advertised aliases:"),
            "Advertised aliases: unknown (not cached)"
        );
        assert_eq!(
            line(&lines, "Encryption:"),
            "Encryption: no encryption state cached"
        );
        assert!(!text.to_lowercase().contains("unencrypted"));
        assert_eq!(
            line(&lines, "Members:"),
            "Members: unknown (not yet observed)"
        );
        assert!(!text.contains("0 joined"));
        assert_eq!(
            line(&lines, "Join rule:"),
            "Join rule: unknown (not cached)"
        );
        assert_eq!(
            line(&lines, "Guest access:"),
            "Guest access: unknown (not cached)"
        );
        assert_eq!(
            line(&lines, "Room version:"),
            "Room version: unknown (not cached)"
        );
        assert_eq!(
            line(&lines, "Upgraded from:"),
            "Upgraded from: unknown (not cached)"
        );
        assert_eq!(line(&lines, "Replaced by:"), "Replaced by: none known");
        assert_eq!(
            line(&lines, "Power levels"),
            "Power levels (configured values, not resolved permissions): unknown (not cached)"
        );
        // Usually unknown, so it stays out of the popup until a tuple exists.
        assert!(!text.contains("Server ACL"));
    }

    #[test]
    fn contentless_statuses_have_distinct_wording() {
        for (status, expected) in [
            ("unavailable", "unavailable (content not retained)"),
            ("invalid", "unavailable (malformed state)"),
            ("too_large", "unavailable (state too large)"),
            (
                "a_status_from_the_future",
                "unavailable (unrecognized status)",
            ),
        ] {
            let mut metadata = all_unknown();
            metadata.join_rules =
                serde_json::from_value(snapshot(status, serde_json::Value::Null)).unwrap();
            metadata.server_acl =
                serde_json::from_value(snapshot(status, serde_json::Value::Null)).unwrap();
            let lines = lines(&loaded(Some(metadata), None, None));

            assert_eq!(line(&lines, "Join rule:"), format!("Join rule: {expected}"));
            assert_eq!(
                line(&lines, "Server ACL:"),
                format!("Server ACL: {expected}")
            );
        }
    }

    #[test]
    fn partial_snapshot_marks_withheld_fields_without_defaults() {
        let mut metadata = full_metadata();
        metadata.power_levels = serde_json::from_value(json!({
            "status": "partial",
            "invalid_fields": ["ban", "users.*"],
            "content": { "kick": 50, "users": { "@admin:example.com": 100 } },
        }))
        .unwrap();
        metadata.aliases = serde_json::from_value(json!({
            "status": "partial",
            "invalid_fields": ["alt_aliases[]"],
            "content": { "alias": "#ops:example.com", "alt_aliases": ["#a:example.com"] },
        }))
        .unwrap();
        metadata.join_rules = serde_json::from_value(json!({
            "status": "partial",
            "invalid_fields": ["join_rule", "allow[]"],
            "content": { "allow": [] },
        }))
        .unwrap();
        let lines = lines(&loaded(Some(metadata), None, None));

        assert!(lines.contains(
            &"  ban withheld (malformed), kick 50, invite unset, redact unset".to_owned()
        ));
        assert!(lines.contains(&"  Users: (some entries withheld)".to_owned()));
        assert_eq!(
            line(&lines, "Advertised aliases:"),
            "Advertised aliases: #a:example.com (some entries withheld)"
        );
        assert_eq!(
            line(&lines, "Join rule:"),
            "Join rule: withheld (malformed) (some conditions withheld)"
        );
    }

    #[test]
    fn redaction_evidence_is_shown_with_and_without_content() {
        let mut metadata = full_metadata();
        metadata.join_rules.redacted = Some(true);
        metadata.history_visibility = MetadataSnapshot {
            status: SnapshotStatus::Unavailable,
            redacted: Some(true),
            ..MetadataSnapshot::default()
        };
        let lines = lines(&loaded(Some(metadata), None, None));

        assert_eq!(
            line(&lines, "Join rule:"),
            "Join rule: restricted (members of !space:example.com; org.example.custom) \
             (redacted; retained fields shown)"
        );
        assert_eq!(
            line(&lines, "History visibility:"),
            "History visibility: redacted"
        );
    }

    #[test]
    fn v12_room_with_no_configured_users_explains_creator_privilege() {
        let mut metadata = full_metadata();
        metadata.creation.content = Some(RoomCreationContent {
            room_version: Some("12".to_owned()),
            additional_creators: Some(vec!["@cofounder:example.com".to_owned()]),
            predecessor: Some(RoomPredecessorContent {
                room_id: "!old:example.com".to_owned(),
            }),
            ..RoomCreationContent::default()
        });
        metadata.power_levels.content = Some(RoomPowerLevelsContent {
            users: Some(Default::default()),
            ..RoomPowerLevelsContent::default()
        });
        let lines = lines(&loaded(Some(metadata), None, None));

        assert_eq!(
            line(&lines, "Creator:"),
            "Creator: @founder:example.com; additional creators: @cofounder:example.com"
        );
        assert!(lines.contains(&"  Users: none configured".to_owned()));
        assert!(lines.iter().any(|line| line.contains("Room version 12+")));
    }

    #[test]
    fn pending_reads_say_so_instead_of_guessing() {
        let mut state = loaded(None, None, None);
        pending(&mut state, 0);
        let loading = lines(&state);
        assert_eq!(line(&loading, "Members:"), "Members: loading…");
        assert_eq!(
            line(&loading, "Encryption, access"),
            "Encryption, access, and room details: loading…"
        );
        assert_eq!(
            line(&loading, "Canonical alias:"),
            "Canonical alias: #summary:example.com"
        );

        let never = detail_lines(&room(), None, TimeFormat::H24, &[]);
        assert_eq!(line(&never, "Members:"), "Members: not loaded");
    }

    #[test]
    fn state_for_another_room_is_not_rendered() {
        let mut state = loaded(Some(full_metadata()), None, None);
        state.key.room_id = "!other:example.com".to_owned();

        let lines = lines(&state);

        assert_eq!(
            line(&lines, "Advertised aliases:"),
            "Advertised aliases: not loaded"
        );
    }

    #[test]
    fn server_shapes_decode_leniently() {
        // A server that predates `member_counts` omits the field entirely.
        let info: RoomInfoDto =
            serde_json::from_value(json!({ "join_rule": "public", "encryption_algorithm": null }))
                .unwrap();
        assert_eq!(info.member_counts, None);
        assert_eq!(
            member_count_line(&View::Loaded(&info), TimeFormat::H24),
            "Members: unavailable (this axon server does not report member counts)"
        );
        let info: RoomInfoDto = serde_json::from_value(json!({
            "member_counts": { "joined": 2, "invited": 0, "observed_at": 5 },
        }))
        .unwrap();
        assert_eq!(
            info.member_counts.flatten().map(|counts| counts.joined),
            Some(2)
        );

        // A snapshot the server does not send reads as unknown.
        let metadata: RoomMetadataDto = serde_json::from_value(json!({})).unwrap();
        assert_eq!(metadata, all_unknown());
    }

    #[tokio::test]
    async fn whereami_fetches_once_and_keeps_failures_explicit() {
        let mut app = app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);

        app.handle_command(crate::command::Command::Whereami).await;
        let generation = app.room_info.generation;
        // A second request while the first is in flight must not start another.
        app.request_room_info(key());
        assert_eq!(app.room_info.generation, generation);

        for _ in 0..Source::ALL.len() {
            let outcome = rx.recv().await.expect("each read reports back");
            app.apply_room_info_outcome(outcome);
        }
        assert!(
            rx.try_recv().is_err(),
            "the duplicate request spawned reads"
        );

        let text = crate::ui::popup_room_info_lines(&app).join("\n");
        assert!(
            text.contains("Members: unavailable (request failed)"),
            "{text}"
        );
        assert!(!text.contains("API support needed"), "{text}");
    }

    /// Serve `connections` requests, answering by the path's last segment,
    /// and return the request targets seen.
    async fn stub_axon(
        connections: usize,
        respond: impl Fn(&str) -> String + Send + 'static,
    ) -> (AxonClient, tokio::task::JoinHandle<Vec<String>>) {
        stub_axon_with_status(connections, move |endpoint| ("200 OK", respond(endpoint))).await
    }

    async fn stub_axon_with_status(
        connections: usize,
        respond: impl Fn(&str) -> (&'static str, String) + Send + 'static,
    ) -> (AxonClient, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let server = tokio::spawn(async move {
            let mut targets = Vec::new();
            for _ in 0..connections {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0; 1024];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    bytes.extend_from_slice(&chunk[..read]);
                }
                let request = String::from_utf8(bytes).unwrap();
                let target = request.split_whitespace().nth(1).unwrap().to_owned();
                let (status, body) = respond(target.rsplit('/').next().unwrap());
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.unwrap();
                // The client may hang up on an oversized body; that is the point.
                let _ = socket.write_all(body.as_bytes()).await;
                targets.push(target);
            }
            targets
        });
        (client, server)
    }

    #[tokio::test]
    async fn whereami_reads_all_five_endpoints_over_http() {
        let (client, server) = stub_axon(Source::ALL.len(), |endpoint| {
            match endpoint {
                "metadata" => json!({ "data": {
                    "encryption": snapshot("available", json!({ "algorithm": "m.megolm.v1.aes-sha2" })),
                    "creation": snapshot("available", json!({ "room_version": "11" })),
                }}),
                "info" => json!({ "data": {
                    "member_counts": { "joined": 412, "invited": 3, "observed_at": 1_700_000_000_000_i64 },
                    "join_rule": "public", "history_visibility": null,
                    "guest_access": null, "encryption_algorithm": null,
                }}),
                "upgrade" => json!({ "data": { "tombstoned_to": null, "upgraded_from": null } }),
                "homeserver_details" => json!({ "data": {
                    "local_aliases": { "status": "available", "aliases": ["#local:example.com"] },
                    "directory_visibility": { "status": "available", "visibility": "private" }
                }}),
                "page?limit=50" => member_page_json(
                    vec![page_member_json("@ada:example.com", "Ada", json!(0))],
                    None,
                    1,
                ),
                other => panic!("unexpected endpoint {other}"),
            }
            .to_string()
        })
        .await;
        let mut app = app();
        app.client = client;
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);

        app.handle_command(crate::command::Command::Whereami).await;
        for _ in 0..Source::ALL.len() {
            let outcome = rx.recv().await.expect("each read reports back");
            app.apply_room_info_outcome(outcome);
        }

        let mut targets = server.await.unwrap();
        targets.sort();
        let base = format!("/v1/accounts/{}/rooms/%21room%3Aexample.com", Uuid::nil());
        assert_eq!(
            targets,
            [
                "homeserver_details",
                "info",
                "members/page?limit=50",
                "metadata",
                "upgrade"
            ]
            .map(|endpoint| format!("{base}/{endpoint}"))
        );
        let lines = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&lines, "Encryption:"),
            "Encryption: m.megolm.v1.aes-sha2"
        );
        assert_eq!(line(&lines, "Room version:"), "Room version: 11");
        assert_eq!(
            line(&lines, "Aliases on your homeserver:"),
            "Aliases on your homeserver: #local:example.com"
        );
        assert_eq!(
            line(&lines, "Directory publication"),
            "Directory publication on your homeserver: private"
        );
        assert!(line(&lines, "Members:").starts_with("Members: 412 joined, 3 invited"));
        assert_eq!(line(&lines, "Members ("), "Members (1 of 1 members shown)");
        assert!(lines.iter().any(|line| line.contains("@ada:example.com")));
        assert_eq!(line(&lines, "Replaced by:"), "Replaced by: none known");
        // Snapshots the stub left out are unknown, not unset.
        assert_eq!(
            line(&lines, "Join rule:"),
            "Join rule: unknown (not cached)"
        );
    }

    #[tokio::test]
    async fn scrolling_pages_the_roster_and_search_queries_axons_full_list() {
        let first = || {
            (0..50)
                .map(|n| {
                    page_member_json(&format!("@member{n:02}:example.com"), "Member", json!(0))
                })
                .collect()
        };
        let (client, server) = stub_axon(3, move |endpoint| {
            match endpoint {
                "page?limit=50" => member_page_json(first(), Some("next?+"), 52),
                "page?limit=50&cursor=next%3F%2B" => member_page_json(
                    vec![
                        page_member_json("@member49:example.com", "Member", json!(0)),
                        page_member_json("@member50:example.com", "Member", json!(0)),
                    ],
                    None,
                    51,
                ),
                "page?limit=50&q=Jos%C3%A9+%26+Co" => member_page_json(
                    vec![page_member_json(
                        "@jose:example.com",
                        "José & Co",
                        json!("infinite"),
                    )],
                    None,
                    1,
                ),
                other => panic!("unexpected endpoint {other}"),
            }
            .to_string()
        })
        .await;
        let mut app = app();
        app.client = client;
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let mut state = loaded(None, None, None);
        state.members.refresh.invalidate();
        app.room_info.state = Some(state);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);

        app.poll_room_info(Instant::now());
        apply_http_member_outcome(&mut app, &mut rx).await;
        let area = Rect::new(0, 0, 120, 30);
        crate::ui::prepare(&mut app, area);
        assert!(app.room_info.reads.is_empty());
        for _ in 0..25 {
            app.handle_key(KeyEvent::from(KeyCode::PageDown)).await;
            crate::ui::prepare(&mut app, area);
            if app.room_info.reads.contains_key(&Source::Members) {
                break;
            }
        }
        assert!(app.room_info.reads.contains_key(&Source::Members));
        apply_http_member_outcome(&mut app, &mut rx).await;
        let page = &app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .members
            .value
            .as_ref()
            .unwrap()
            .page;
        assert_eq!(page.members.len(), 51);
        assert_eq!(
            page.members.last().unwrap().user_id,
            "@member50:example.com"
        );
        assert!(page.next_cursor.is_none());

        app.handle_key(ctrl('f')).await;
        app.handle_paste("Jos".to_owned());
        app.handle_paste("é & Co ".to_owned());
        let deadline = app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_search_at
            .unwrap();
        app.poll_room_info(deadline - Duration::from_millis(1));
        assert!(app.room_info.reads.is_empty());
        app.poll_room_info(deadline);
        apply_http_member_outcome(&mut app, &mut rx).await;

        let lines = &app.room_info.state.as_ref().unwrap().member_lines;
        assert_eq!(lines[0], "Members (1 of 1 matches shown)");
        assert!(lines
            .iter()
            .any(|line| line.contains("@jose:example.com  Creator · Power level ∞")));
        assert!(!lines.iter().any(|line| line.contains("@member")));
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_tall_popup_with_the_first_page_visible_fetches_one_more_without_scrolling() {
        let (client, server) = stub_axon(3, |endpoint| {
            let (start, end, next) = match endpoint {
                "page?limit=50" => (0, 50, Some("second")),
                "page?limit=50&cursor=second" => (50, 100, Some("third")),
                "page?limit=50&cursor=third" => (100, 120, None),
                other => panic!("unexpected endpoint {other}"),
            };
            let members = (start..end)
                .map(|n| {
                    page_member_json(&format!("@member{n:03}:example.com"), "Member", json!(0))
                })
                .collect();
            member_page_json(members, next, 120).to_string()
        })
        .await;
        let mut app = app();
        app.client = client;
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let mut state = loaded(None, None, None);
        state.members.refresh.invalidate();
        app.room_info.state = Some(state);
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);

        app.poll_room_info(Instant::now());
        apply_http_member_outcome(&mut app, &mut rx).await;
        let area = Rect::new(0, 0, 120, 200);
        crate::ui::prepare(&mut app, area);
        assert_eq!(app.popup_scroll, 0);
        let popup = app.frame.popup.as_ref().unwrap();
        assert!(popup.lines.len() <= popup.page_size);
        let first_layout = app.room_info.generation;
        assert!(app.room_info.reads.contains_key(&Source::Members));
        crate::ui::prepare(&mut app, area);
        assert_eq!(app.room_info.generation, first_layout);

        apply_http_member_outcome(&mut app, &mut rx).await;
        crate::ui::prepare(&mut app, area);
        assert!(crate::ui::popup_room_info_lines(&app)
            .contains(&"Members (100 of 120 members shown)".to_owned()));
        assert!(app.room_info.reads.is_empty());
        assert_eq!(app.room_info.generation, first_layout);
        app.handle_key(KeyEvent::from(KeyCode::Down)).await;
        crate::ui::prepare(&mut app, area);
        assert_eq!(app.popup_scroll, 0);
        assert!(app.room_info.reads.contains_key(&Source::Members));
        apply_http_member_outcome(&mut app, &mut rx).await;
        assert!(crate::ui::popup_room_info_lines(&app)
            .contains(&"Members (120 of 120 members shown)".to_owned()));
        assert_eq!(server.await.unwrap().len(), 3);
    }

    async fn apply_http_member_outcome(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<RoomInfoOutcome>,
    ) {
        let outcome = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("member read finished")
            .expect("member outcome");
        assert!(
            matches!(outcome.part, RoomInfoPart::Members(Ok(_))),
            "{:?}",
            outcome.part
        );
        app.apply_room_info_outcome(outcome);
    }

    #[test]
    fn editing_the_query_rejects_an_already_queued_result() {
        let mut app = app();
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let mut state = loaded(None, None, None);
        state.members.refresh.request = Some(1);
        app.room_info.state = Some(state);
        assert!(app.begin_member_filter());
        app.push_member_filter_char('n');

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 1,
            part: RoomInfoPart::Members(Ok(member_update(vec![listed_member(
                "join",
                "@old:example.com",
                Some("Old"),
            )]))),
        });

        let state = app.room_info.state.as_ref().unwrap();
        assert!(state.members.value.is_none());
        assert_eq!(state.member_filter, "n");
        assert_eq!(state.member_lines, ["Member list: searching…"]);
    }

    #[tokio::test]
    async fn replay_replaces_the_loaded_slice_from_page_one() {
        let entries = |from, to| {
            (from..to)
                .map(|n| {
                    page_member_json(&format!("@member{n:02}:example.com"), "Member", json!(0))
                })
                .collect::<Vec<_>>()
        };
        let (client, server) = stub_axon(2, move |endpoint| {
            match endpoint {
                "page?limit=51&q=member" => member_page_json(entries(1, 51), Some("fresh"), 52),
                "page?limit=1&q=member&cursor=fresh" => {
                    member_page_json(entries(51, 52), Some("more"), 52)
                }
                other => panic!("unexpected endpoint {other}"),
            }
            .to_string()
        })
        .await;
        let list = member_list(
            (0..51)
                .map(|n| {
                    listed_member(
                        "join",
                        &format!("@member{n:02}:example.com"),
                        Some("Member"),
                    )
                })
                .collect(),
        );
        let update = MemberRead::new(Some(&list), false)
            .run(&client, &key(), "member")
            .await
            .unwrap();
        let MemberUpdate::Replace(new) = update else {
            panic!("expected one replacement");
        };
        assert_eq!(new.page.members.len(), 51);
        assert_eq!(new.page.members[0].user_id, "@member01:example.com");
        assert_eq!(new.page.members[50].user_id, "@member51:example.com");
        assert_eq!(new.page.next_cursor.as_deref(), Some("more"));
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_expired_append_cursor_restarts_from_page_one() {
        let (client, server) = stub_axon_with_status(2, |endpoint| match endpoint {
            "page?limit=50&cursor=expired" => (
                "400 Bad Request",
                json!({ "error": { "code": "bad_request", "message": "member cursor expired, restart paging" } })
                    .to_string(),
            ),
            "page?limit=50" => (
                "200 OK",
                member_page_json(
                    vec![page_member_json("@new:example.com", "New", json!(15))],
                    None,
                    1,
                )
                .to_string(),
            ),
            other => panic!("unexpected endpoint {other}"),
        })
        .await;
        let mut old = member_list(vec![listed_member("join", "@old:example.com", Some("Old"))]);
        old.page.next_cursor = Some("expired".to_owned());
        let update = MemberRead::new(Some(&old), true)
            .run(&client, &key(), "")
            .await
            .unwrap();
        let MemberUpdate::Replace(new) = update else {
            panic!("expected a replacement");
        };
        assert_eq!(new.page.members[0].user_id, "@new:example.com");
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_non_cursor_bad_request_does_not_restart_member_paging() {
        let (client, server) = stub_axon_with_status(1, |endpoint| {
            assert_eq!(endpoint, "page?limit=50&cursor=next");
            (
                "400 Bad Request",
                json!({ "error": { "code": "bad_request", "message": "invalid room ID" } })
                    .to_string(),
            )
        })
        .await;
        let mut list = member_list(vec![listed_member("join", "@old:example.com", Some("Old"))]);
        list.page.next_cursor = Some("next".to_owned());

        let result = MemberRead::new(Some(&list), true)
            .run(&client, &key(), "")
            .await;

        assert!(matches!(result, Err(ReadFailure::Failed)));
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn oversized_room_reads_are_refused() {
        let (client, _server) = stub_axon(1, |_| {
            format!(
                r#"{{"data":{{"padding":"{}"}}}}"#,
                "x".repeat(3 * 1024 * 1024)
            )
        })
        .await;

        let result = client.room_info(Uuid::nil(), "!room:example.com").await;

        assert!(
            matches!(&result, Err(err) if err.to_string().contains("size limit")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn oversized_member_list_is_refused() {
        let (client, _server) = stub_axon(1, |_| {
            format!(
                r#"{{"data":[{{"user_id":"@a:example.com","membership":"join","display_name":"{}"}}]}}"#,
                "x".repeat(crate::api::ROOM_MEMBER_PAGE_LIMIT)
            )
        })
        .await;

        let result = client
            .room_member_page(Uuid::nil(), "!room:example.com", "", None, 50)
            .await;

        assert!(
            matches!(&result, Err(err) if err.to_string().contains("size limit")),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn sender_name_member_read_accepts_a_body_over_the_whereami_cap() {
        let (client, _server) = stub_axon(1, |_| {
            format!(
                r#"{{"data":[{{"user_id":"@a:example.com","membership":"join","display_name":"{}"}}]}}"#,
                "x".repeat(crate::api::ROOM_MEMBER_PAGE_LIMIT)
            )
        })
        .await;

        let result = client.room_members(Uuid::nil(), "!room:example.com").await;

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn labels_and_gaps_are_coloured_without_changing_the_text() {
        let colors = TuiConfig::test_default().colors;
        let label = Style::default().fg(colors.selected_room);
        let gap = Style::default().fg(colors.input_hint);
        let spans = |text: &str| {
            let line = styled_line(text.to_owned(), &colors);
            assert_eq!(line.to_string(), text, "styling must not alter the text");
            line.spans
                .into_iter()
                .map(|span| (span.content.into_owned(), span.style))
                .collect::<Vec<_>>()
        };

        // Only the first separator splits: the value keeps its own colons.
        assert_eq!(
            spans("Matrix ID: !room:example.com"),
            [
                ("Matrix ID: ".to_owned(), label),
                ("!room:example.com".to_owned(), Style::default())
            ]
        );
        assert_eq!(
            spans("Guest access: unknown (not cached)"),
            [
                ("Guest access: ".to_owned(), label),
                ("unknown (not cached)".to_owned(), gap)
            ]
        );
        assert_eq!(
            spans("Power levels (configured values, not resolved permissions):"),
            [(
                "Power levels (configured values, not resolved permissions):".to_owned(),
                label
            )]
        );
        // List entries and prose stay plain, colon or not.
        for plain in [
            "  Re: lunch  @alice:example.com  (join)",
            "    m.room.name  50",
            "Latest refresh failed; some details above may be out of date.",
        ] {
            assert_eq!(spans(plain), [(plain.to_owned(), Style::default())]);
        }
    }

    #[test]
    fn wrapping_keeps_words_styles_and_every_character() {
        let label = Style::default().fg(ratatui::style::Color::Cyan);
        let line = Line::from(vec![
            Span::styled("Advertised aliases: ", label),
            Span::raw("#one:example.com, #two:example.com, #three:example.com"),
        ]);
        let text = line.to_string();

        let rows = wrap_styled_line(line, 30);

        assert!(rows.len() > 1);
        assert!(rows.iter().all(|row| row.width() <= 30), "{rows:#?}");
        // Nothing is dropped or reordered, and no alias is split.
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let joined = rows
            .iter()
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(words(&joined), words(&text));
        assert!(rows
            .iter()
            .any(|row| row.to_string().trim() == "#two:example.com,"));
        // The label keeps its colour; continuation rows hang two columns in,
        // unstyled, and never start with the space that was broken at.
        assert_eq!(rows[0].spans[0].style, label);
        for row in &rows[1..] {
            let text = row.to_string();
            assert!(
                text.starts_with("  ") && !text.starts_with("   "),
                "{text:?}"
            );
            assert_eq!(row.spans[0].style, Style::default());
        }

        // A word wider than the row is broken rather than overflowing.
        let rows = wrap_styled_line(Line::from("x".repeat(25)), 10);
        assert_eq!(
            rows.iter().map(|row| row.width()).collect::<Vec<_>>(),
            [10, 10, 9]
        );
        assert_eq!(wrap_styled_line(Line::from(""), 10).len(), 1);
        // Too narrow to hang an indent, or to hold one wide character: still
        // terminates, one character per row.
        assert_eq!(wrap_styled_line(Line::from("ab"), 1).len(), 2);
        assert_eq!(wrap_styled_line(Line::from("日本"), 1).len(), 2);
    }

    /// `wrap_styled_line` as it was before it kept a running row width:
    /// it summed the row again for every character.
    ///
    /// A deliberate copy, kept as the oracle for
    /// `wrapping_by_running_width_matches_resumming_the_row`. It must change
    /// together with `wrap_styled_line`'s rules (hanging indent, carried
    /// words): when that test fails after an intended rule change, update
    /// this copy to match rather than treating it as a regression.
    fn rewrap_by_resumming(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
        let width = width.max(1);
        let cells: Vec<(char, Style)> = line
            .spans
            .iter()
            .flat_map(|span| span.content.chars().map(|ch| (ch, span.style)))
            .collect();
        let cell_width = |cells: &[(char, Style)]| -> usize {
            cells.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum()
        };
        let indent = cells.iter().take_while(|(ch, _)| *ch == ' ').count();
        let hang = if indent + 2 < width { indent + 2 } else { 0 };
        let mut rows: Vec<Vec<(char, Style)>> = Vec::new();
        let mut row: Vec<(char, Style)> = Vec::new();
        let mut text_start = indent;
        for (ch, style) in cells {
            let ch_width = ch.width().unwrap_or(0);
            if row.len() > text_start && cell_width(&row) + ch_width > width {
                let mut next = vec![(' ', Style::default()); hang];
                let word_start = row[text_start..]
                    .iter()
                    .rposition(|(cell, _)| *cell == ' ')
                    .map(|space| text_start + space + 1)
                    .filter(|start| {
                        ch != ' ' && hang + cell_width(&row[*start..]) + ch_width <= width
                    });
                if let Some(start) = word_start {
                    next.extend(row.split_off(start));
                }
                rows.push(std::mem::replace(&mut row, next));
                text_start = hang;
                if ch == ' ' {
                    continue;
                }
            }
            row.push((ch, style));
        }
        rows.push(row);
        rows.into_iter()
            .map(|row| {
                let mut spans: Vec<Span<'static>> = Vec::new();
                for (ch, style) in row {
                    match spans.last_mut() {
                        Some(span) if span.style == style => span.content.to_mut().push(ch),
                        _ => spans.push(Span::styled(ch.to_string(), style)),
                    }
                }
                Line::from(spans)
            })
            .collect()
    }

    #[test]
    fn wrapping_by_running_width_matches_resumming_the_row() {
        let label = Style::default().fg(ratatui::style::Color::Cyan);
        let lines = [
            Line::from(vec![
                Span::styled("Topic: ", label),
                Span::raw("日本語の部屋 with mixed 漢字 words and a verylongunbrokenword 🐟🐟 end"),
            ]),
            Line::from("    田中 太郎  @tanaka:example.com  100"),
            Line::from("      indented  words  with  double  spaces  and 全角 text"),
            Line::from("x".repeat(70)),
            Line::from(" 一 二 三 四 五 六 七 八 九 十 百 千 万"),
            Line::from(""),
        ];
        for line in lines {
            for width in 1..=40 {
                assert_eq!(
                    wrap_styled_line(line.clone(), width),
                    rewrap_by_resumming(line.clone(), width),
                    "{line:?} at width {width}"
                );
            }
        }
    }

    #[test]
    fn wrapping_an_indented_entry_never_emits_a_blank_row() {
        // The only spaces before the overflow are the entry's own indent.
        let entry = format!("    @{}:example.com  100", "u".repeat(40));

        let rows: Vec<String> = wrap_styled_line(Line::from(entry.clone()), 30)
            .iter()
            .map(|row| row.to_string())
            .collect();

        assert!(rows.iter().all(|row| !row.trim().is_empty()), "{rows:#?}");
        assert!(rows
            .iter()
            .all(|row| Line::from(row.as_str()).width() <= 30));
        assert!(rows[0].starts_with("    @uuu"));
        // Continuations sit two columns inside the entry's indent.
        assert!(rows[1..]
            .iter()
            .all(|row| row.starts_with("      ") && !row.starts_with("       ")));
        let unwrapped: String = rows.concat().replace(' ', "");
        assert_eq!(unwrapped, entry.replace(' ', ""));

        // Too narrow to hang an indent: the indent's own spaces must still
        // not be taken as the place to break.
        let narrow: Vec<String> = wrap_styled_line(Line::from("    abcdef"), 6)
            .iter()
            .map(|row| row.to_string())
            .collect();
        assert_eq!(narrow, ["    ab", "cdef"]);
    }

    #[test]
    fn room_supplied_text_is_neither_dimmed_as_a_gap_nor_sent_raw() {
        let colors = TuiConfig::test_default().colors;
        let gap = Style::default().fg(colors.input_hint);

        // A topic that happens to start like a gap phrase is still a topic.
        let topic = styled_line("Topic: unavailable on weekends".to_owned(), &colors);
        assert_eq!(topic.spans[1].style, Style::default());
        let detail = styled_line(
            "Guest access: unavailable (malformed state)".to_owned(),
            &colors,
        );
        assert_eq!(detail.spans[1].style, gap);

        // Escape sequences and line breaks from room state never reach the
        // terminal, and cannot add rows the pager did not count.
        let hostile = styled_line(
            "Advertised aliases: #a\u{1b}[2J:x\nName: spoofed".to_owned(),
            &colors,
        );
        let text = hostile.to_string();
        assert!(!text.contains(char::is_control), "{text:?}");
        assert_eq!(text, "Advertised aliases: #a\u{fffd}[2J:x Name: spoofed");
    }

    #[test]
    fn a_loaded_upgrade_read_never_leaves_an_empty_value() {
        // `/upgrade` answered; `/metadata` has not, or failed.
        for failure in [None, Some(ReadFailure::Failed)] {
            let mut state = loaded(None, None, Some(RoomUpgradeDto::default()));
            state.metadata.refresh.request = Some(0);
            state.metadata.failure = failure;
            let lines = lines(&state);

            assert_eq!(line(&lines, "Upgraded from:"), "Upgraded from: none known");
            assert!(lines.iter().all(|line| !line.ends_with(": ")), "{lines:#?}");
        }
    }

    #[tokio::test]
    async fn a_retry_keeps_the_last_failure_until_its_result_arrives() {
        let mut app = app();
        let (tx, _rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);
        let mut state = loaded(Some(full_metadata()), None, None);
        state.metadata.failure = Some(ReadFailure::Failed);
        state.info.failure = Some(ReadFailure::Failed);
        app.room_info.state = Some(state);
        let before = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&before, "Members:"),
            "Members: unavailable (request failed)"
        );
        assert!(before
            .iter()
            .any(|line| line.starts_with("Latest refresh failed")));

        app.request_room_info(key());

        let during = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&during, "Members:"),
            "Members: unavailable (request failed)"
        );
        assert!(during
            .iter()
            .any(|line| line.starts_with("Latest refresh failed")));
        // The data it already had stays up while the retry runs.
        assert_eq!(line(&during, "Room version:"), "Room version: 11");
        assert_eq!(
            app.room_info.state.as_ref().unwrap().metadata.failure,
            Some(ReadFailure::Failed)
        );

        app.cancel_room_info_refresh();

        let state = app.room_info.state.as_ref().unwrap();
        assert_eq!(state.metadata.failure, Some(ReadFailure::Failed));
        assert!(state.metadata.value.is_some());
        assert_eq!(state.info.failure, Some(ReadFailure::Failed));
    }

    #[tokio::test]
    async fn an_older_server_without_the_endpoint_is_not_a_failed_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut chunk = [0; 2048];
                let _ = socket.read(&mut chunk).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        let mut app = app();
        app.client = client;
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);

        app.request_room_info(key());
        for _ in 0..Source::ALL.len() {
            let outcome = rx.recv().await.expect("each read reports back");
            app.apply_room_info_outcome(outcome);
        }

        let lines = crate::ui::popup_room_info_lines(&app);
        assert_eq!(
            line(&lines, "Members:"),
            "Members: unavailable (this axon server does not provide it)"
        );
        assert_eq!(
            line(&lines, "Encryption, access"),
            "Encryption, access, and room details: unavailable (this axon server does not provide it)"
        );
    }

    #[test]
    fn a_field_taller_than_the_popup_can_be_scrolled_to_its_end() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut aliases: Vec<String> = (0..200).map(|n| format!("#a{n}:example.com")).collect();
        aliases.push("#FINALALIAS:example.com".to_owned());
        let mut metadata = all_unknown();
        metadata.aliases = serde_json::from_value(snapshot(
            "available",
            json!({ "alias": "#ops:example.com", "alt_aliases": aliases }),
        ))
        .unwrap();
        let mut app = app();
        app.room_info.state = Some(loaded(Some(metadata), None, None));
        app.mode = crate::app::Mode::Popup(crate::app::PopupKind::RoomInfo);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let mut seen_at = None;
        let mut rows = 0;
        for scroll in 0..2000 {
            app.popup_scroll = scroll;
            let frame = terminal
                .draw(|frame| {
                    crate::ui::prepare(&mut app, frame.area());
                    crate::ui::draw(frame, &mut app);
                })
                .unwrap();
            let screen: String = frame
                .buffer
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            if screen.contains("FINALALIAS") {
                seen_at.get_or_insert(scroll);
            }
            rows = app.frame.popup.as_ref().unwrap().lines.len();
            if app.popup_scroll < scroll {
                break; // clamped: every offset has been drawn
            }
        }

        assert!(
            seen_at.is_some(),
            "the final advertised alias never appears at any popup scroll offset"
        );
        // Paged row by row: the list spans several 22-row pages.
        assert!(
            rows > 60,
            "expected the alias list as many rows, got {rows}"
        );
    }

    /// Hold every connection open and report how many are open at once.
    async fn stalled_axon() -> (
        AxonClient,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
        let (open, accepted) = (
            std::sync::Arc::new(AtomicUsize::new(0)),
            std::sync::Arc::new(AtomicUsize::new(0)),
        );
        let counters = (open.clone(), accepted.clone());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let (open, accepted) = counters.clone();
                open.fetch_add(1, Ordering::SeqCst);
                accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    // Never answer; a read of 0 (or an error) is the client hanging up.
                    let mut chunk = [0; 1024];
                    while matches!(socket.read(&mut chunk).await, Ok(read) if read > 0) {}
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        (client, open, accepted)
    }

    #[tokio::test]
    async fn changing_rooms_does_not_accumulate_pending_reads() {
        use std::sync::atomic::Ordering;
        let (client, open, accepted) = stalled_axon().await;
        let mut app = app();
        app.client = client;
        let (tx, _rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);
        let reads = Source::ALL.len();
        let mut other = key();
        other.room_id = "!other:example.com".to_owned();
        let settle = |target: usize, counter: std::sync::Arc<std::sync::atomic::AtomicUsize>| async move {
            for _ in 0..500 {
                if counter.load(Ordering::SeqCst) == target {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };

        // A, B, A while axon answers nothing: each batch must reach the server
        // before the next replaces it, or the abort would be untested.
        for (round, room) in [key(), other, key()].into_iter().enumerate() {
            app.request_room_info(room);
            settle((round + 1) * reads, accepted.clone()).await;
            assert_eq!(accepted.load(Ordering::SeqCst), (round + 1) * reads);
        }
        settle(reads, open.clone()).await;

        assert_eq!(
            open.load(Ordering::SeqCst),
            reads,
            "one fetch should bound live reads to {reads}"
        );
    }

    #[test]
    fn stale_and_superseded_results_are_dropped() {
        let mut app = app();
        let mut state = loaded(None, None, None);
        pending(&mut state, 2);
        app.room_info.state = Some(state);
        let info = || RoomInfoPart::Info(Ok(RoomInfoDto::default()));

        let mut other = key();
        other.room_id = "!other:example.com".to_owned();
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: other.clone(),
            generation: 2,
            part: info(),
        });
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: other,
            generation: 2,
            part: RoomInfoPart::Members(Ok(member_update(vec![listed_member(
                "join",
                "@other:example.com",
                Some("Other"),
            )]))),
        });
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 1,
            part: info(),
        });
        let state = app.room_info.state.as_ref().unwrap();
        assert!(state.info.value.is_none());
        assert!(state.members.value.is_none());
        assert_eq!(state.info.refresh.request, Some(2));

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 2,
            part: info(),
        });
        assert!(app.room_info.state.as_ref().unwrap().info.value.is_some());
    }

    #[test]
    fn failed_refresh_keeps_last_good_data_and_flags_it() {
        let mut app = app();
        let mut state = loaded(Some(full_metadata()), None, None);
        pending(&mut state, 0);
        app.room_info.state = Some(state);

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 0,
            part: RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
        });

        let lines = crate::ui::popup_room_info_lines(&app);
        assert_eq!(line(&lines, "Room version:"), "Room version: 11");
        assert!(lines
            .iter()
            .any(|line| line.starts_with("Latest refresh failed")));
    }

    fn listed_member(membership: &str, user_id: &str, name: Option<&str>) -> RoomPageMember {
        RoomPageMember {
            user_id: user_id.to_owned(),
            membership: membership.to_owned(),
            display_name: name.map(str::to_owned),
            power_level: Some(MemberPower::Numeric(0)),
            is_creator: Some(false),
        }
    }

    fn member_list(members: Vec<RoomPageMember>) -> MemberList {
        let mut list = MemberList::default();
        list.add_page(RoomMemberPage {
            total: members.len(),
            members,
            complete: true,
            roles: MemberRoles::Resolved,
            ..RoomMemberPage::default()
        });
        list
    }

    fn member_update(members: Vec<RoomPageMember>) -> MemberUpdate {
        MemberUpdate::Replace(member_list(members))
    }

    fn member_list_lines(room: &RoomDto, state: Option<&RoomInfoState>) -> Vec<String> {
        state
            .filter(|state| state.key == RoomKey::from(room))
            .map_or_else(
                || vec![MEMBER_LIST_NOT_LOADED.to_owned()],
                |state| state.member_lines.clone(),
            )
    }

    fn page_member_json(user_id: &str, name: &str, power: serde_json::Value) -> serde_json::Value {
        json!({ "user_id": user_id, "display_name": name, "membership": "join",
            "power_level": power, "is_creator": power == "infinite" })
    }

    fn member_page_json(
        members: Vec<serde_json::Value>,
        cursor: Option<&str>,
        total: usize,
    ) -> serde_json::Value {
        json!({ "data": {
            "members": members, "next_cursor": cursor, "total": total, "complete": true,
            "snapshot": { "status": "available", "fetched_at": 42, "refresh": { "state": "idle" } },
            "roles": "resolved",
        }})
    }

    fn room_info_with(members: Vec<RoomPageMember>, info: Option<RoomInfoDto>) -> RoomInfoState {
        let mut state = with_members(members, info);
        state.metadata.value = Some(full_metadata());
        store_member_lines(&mut state);
        state
    }

    fn with_members(members: Vec<RoomPageMember>, info: Option<RoomInfoDto>) -> RoomInfoState {
        let mut state = loaded(None, info, None);
        state.members.value = Some(member_list(members));
        store_member_lines(&mut state);
        state
    }

    fn counts(joined: i64) -> RoomInfoDto {
        RoomInfoDto {
            identity_changes: None,
            member_counts: Some(Some(RoomMemberCountsDto {
                joined,
                invited: 0,
                observed_at: 5,
            })),
        }
    }

    /// What the popup shows, as plain text rows.
    fn popup_rows(app: &mut App, area: Rect) -> Vec<String> {
        crate::ui::prepare(app, area);
        let popup = app.frame.popup.as_ref().expect("room info popup");
        popup
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    /// The popup as it was built before the member rows were cached: every
    /// line styled and wrapped on the spot.
    fn rewrapped(app: &App, width: usize) -> Vec<Line<'static>> {
        crate::ui::popup_room_info_lines(app)
            .into_iter()
            .flat_map(|line| wrap_styled_line(styled_line(line, &app.colors), width))
            .collect()
    }

    #[test]
    fn cached_member_rows_match_a_full_rewrap_as_the_popup_changes() {
        let long_name = "Ada with a display name long enough to wrap the row";
        let mut app = app();
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let check = |app: &mut App, area: Rect| {
            crate::ui::prepare(app, area);
            let popup = app.frame.popup.as_ref().expect("room info popup");
            let (shown, width) = (popup.lines.clone(), usize::from(popup.area.width - 2));
            assert_eq!(shown, rewrapped(app, width));
        };

        // Before the roster arrives the section is a styled `Member list:`
        // row, so a config reload's colours must reach the cached copy.
        let mut pending = loaded(None, None, None);
        store_member_lines(&mut pending);
        app.room_info.state = Some(pending);
        check(&mut app, Rect::new(0, 0, 120, 30));
        app.colors.selected_room = ratatui::style::Color::Magenta;
        check(&mut app, Rect::new(0, 0, 120, 30));

        app.room_info.state = Some(room_info_with(
            vec![
                listed_member("join", "@ada:example.com", Some(long_name)),
                listed_member("join", "@bob:example.com", Some("Bob")),
                listed_member("invite", "@cy:example.com", None),
            ],
            Some(counts(3)),
        ));
        check(&mut app, Rect::new(0, 0, 120, 30));
        // A narrower popup re-wraps the cached rows.
        check(&mut app, Rect::new(0, 0, 40, 30));
        // A filter rebuilds the section, and so its rows.
        assert!(app.begin_member_filter());
        app.push_member_filter_char('b');
        check(&mut app, Rect::new(0, 0, 40, 30));
        assert!(!popup_rows(&mut app, Rect::new(0, 0, 40, 30))
            .iter()
            .any(|row| row.contains("@ada")));
        // So does a new roster.
        app.clear_member_filter();
        let state = app.room_info.state.as_mut().expect("room info");
        state.members.value = Some(member_list(vec![listed_member(
            "join",
            "@dee:example.com",
            Some("Dee"),
        )]));
        store_member_lines(state);
        check(&mut app, Rect::new(0, 0, 40, 30));
        assert!(popup_rows(&mut app, Rect::new(0, 0, 40, 30))
            .iter()
            .any(|row| row.contains("@dee")));
    }

    #[test]
    fn a_large_roster_is_wrapped_once_not_on_every_frame() {
        let members = (0..5_000)
            .map(|n| {
                listed_member(
                    "join",
                    &format!("@user{n}:example.com"),
                    Some(&format!("User {n}")),
                )
            })
            .collect();
        let mut app = app();
        app.room_info.state = Some(room_info_with(members, Some(counts(13_917))));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let area = Rect::new(0, 0, 120, 30);

        let rows = popup_rows(&mut app, area);
        assert!(rows.iter().any(|row| row.contains("@user4999:example.com")));
        // Mark the cached rows. Frames that change nothing, scrolled or not,
        // show the mark: they reuse the rows instead of wrapping them again.
        let state = app.room_info.state.as_mut().expect("room info");
        let cached = state
            .member_rows
            .as_mut()
            .expect("the first frame fills the cache");
        cached.rows[0] = Line::from("cached row");
        app.popup_scroll = 0;
        assert!(popup_rows(&mut app, area).contains(&"cached row".to_owned()));
        app.popup_scroll = 400;
        crate::ui::prepare(&mut app, area);
        app.popup_scroll = 0;
        assert!(popup_rows(&mut app, area).contains(&"cached row".to_owned()));
        // A different width wraps them again.
        assert!(!popup_rows(&mut app, Rect::new(0, 0, 100, 30)).contains(&"cached row".to_owned()));
    }

    #[test]
    fn member_coverage_and_role_wording_follow_the_page() {
        use crate::api::PrivilegedMemberPower;
        let mut founder = listed_member("join", "@founder:example.com", Some("Founder"));
        founder.power_level = Some(MemberPower::Privileged(PrivilegedMemberPower::Infinite));
        founder.is_creator = Some(true);
        let mut state = with_members(
            vec![
                founder,
                listed_member("join", "@peer:example.com", Some("Peer")),
            ],
            Some(counts(412)),
        );
        assert_eq!(state.member_lines[0], "Members (2 of 2 members shown)");
        assert_eq!(state.member_lines[1], "Full member list available.");
        assert!(state.member_lines[3].contains("Creator · Power level ∞"));
        assert!(state.member_lines[4].contains("@peer:example.com  Power level 0"));

        for (status, refresh_state, failure, expected) in [
            (
                HomeserverDetailStatus::Unknown,
                DetailRefreshState::Queued,
                None,
                "Fetching the full member list…",
            ),
            (
                HomeserverDetailStatus::TooLarge,
                DetailRefreshState::Idle,
                None,
                "room too large",
            ),
            (
                HomeserverDetailStatus::Forbidden,
                DetailRefreshState::Idle,
                None,
                "homeserver denied access",
            ),
            (
                HomeserverDetailStatus::Available,
                DetailRefreshState::Idle,
                Some("timeout"),
                "timed out",
            ),
        ] {
            let page = &mut state.members.value.as_mut().unwrap().page;
            page.complete = false;
            page.roles = MemberRoles::Unavailable;
            page.snapshot = RoomMemberSnapshot {
                status,
                fetched_at: None,
                refresh: DetailRefreshDto {
                    state: refresh_state,
                    failure: failure.map(str::to_owned),
                    next_attempt_at: failure.map(|_| 1_700_000_000_000),
                },
            };
            store_member_lines(&mut state);
            assert!(
                state.member_lines[1].contains(expected),
                "{:?}",
                state.member_lines
            );
            assert!(state
                .member_lines
                .iter()
                .any(|line| line.contains("Power level unavailable")));
            assert_eq!(
                state
                    .member_lines
                    .iter()
                    .any(|line| line.starts_with("Next homeserver retry:")),
                failure.is_some()
            );
        }
    }

    #[test]
    fn member_section_uses_server_order_and_groups_current_members() {
        let state = with_members(
            vec![
                listed_member("join", "@jose:example.com", Some("José")),
                listed_member("join", "@zoe:example.com", Some("Zoë")),
                listed_member("invite", "@ada:example.com", None),
                listed_member("knock", "@knock:example.com", None),
                listed_member("ban", "@ban:example.com", Some("Ban")),
            ],
            None,
        );
        assert_eq!(
            &state.member_lines[2..],
            [
                "  Joined",
                "    José  @jose:example.com  Power level 0",
                "    Zoë  @zoe:example.com  Power level 0",
                "  Invited",
                "    unknown  @ada:example.com  Power level 0",
                "  Knocking",
                "    unknown  @knock:example.com  Power level 0",
                "  Banned",
                "    Ban  @ban:example.com  Power level 0",
            ]
        );
    }

    #[test]
    fn member_list_ignores_timeline_membership_events() {
        let mut app = app();
        let mut state = with_members(
            vec![listed_member("join", "@bob:example.com", Some("Bob"))],
            Some(counts(1)),
        );
        state.metadata.value = Some(full_metadata());
        store_member_lines(&mut state);
        app.room_info.state = Some(state);
        app.messages.events.insert(
            key(),
            vec![crate::api::EventDto {
                account_id: Uuid::nil(),
                event_id: "$member:example.com".to_owned(),
                room_id: "!room:example.com".to_owned(),
                sender: "@alice:example.com".to_owned(),
                state_key: Some("@alice:example.com".to_owned()),
                arrival_order: 0,
                origin_ts: 0,
                event_type: "m.room.member".to_owned(),
                content: Some(json!({
                    "membership": "join",
                    "displayname": "Alice"
                })),
                body: None,
                relates_to: None,
                redacted: false,
                redaction_event_id: None,
                redaction_arrival_order: None,
                reactions: None,
                utd_reason: None,
                poll: None,
                sender_trust: None,
            }],
        );

        let text = crate::ui::popup_room_info_lines(&app).join("\n");

        assert!(text.contains("Bob  @bob:example.com"));
        assert!(!text.contains("@alice:example.com"));
        assert!(!text.contains("loaded timeline"));
    }

    #[test]
    fn a_failed_member_read_does_not_fall_back_to_the_timeline() {
        let mut app = app();
        let mut state = loaded(None, Some(counts(4)), None);
        state.members.failure = Some(ReadFailure::Failed);
        store_member_lines(&mut state);
        app.room_info.state = Some(state);
        app.messages.events.insert(
            key(),
            vec![crate::api::EventDto {
                account_id: Uuid::nil(),
                event_id: "$member:example.com".to_owned(),
                room_id: "!room:example.com".to_owned(),
                sender: "@alice:example.com".to_owned(),
                state_key: Some("@alice:example.com".to_owned()),
                arrival_order: 0,
                origin_ts: 0,
                event_type: "m.room.member".to_owned(),
                content: Some(json!({ "membership": "join", "displayname": "Alice" })),
                body: None,
                relates_to: None,
                redacted: false,
                redaction_event_id: None,
                redaction_arrival_order: None,
                reactions: None,
                utd_reason: None,
                poll: None,
                sender_trust: None,
            }],
        );

        let text = crate::ui::popup_room_info_lines(&app).join("\n");

        assert!(text.contains("Member list: unavailable (request failed)"));
        assert!(!text.contains("@alice:example.com"));
        assert!(!text.contains("loaded timeline"));
    }

    #[test]
    fn failed_member_refresh_keeps_the_loaded_list() {
        let mut app = app();
        let mut state = with_members(
            vec![listed_member("join", "@alice:example.com", Some("Alice"))],
            Some(counts(1)),
        );
        pending(&mut state, 1);
        app.room_info.state = Some(state);

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 1,
            part: RoomInfoPart::Members(Err(ReadFailure::Failed)),
        });

        let lines = crate::ui::popup_room_info_lines(&app);
        assert!(lines
            .iter()
            .any(|line| line.contains("Alice  @alice:example.com")));
        assert!(lines
            .iter()
            .any(|line| line.starts_with("Latest refresh failed")));
    }

    #[test]
    fn pruning_the_room_drops_its_information() {
        let mut app = app();
        app.room_info.state = Some(loaded(Some(full_metadata()), None, None));
        let mut other = key();
        other.room_id = "!other:example.com".to_owned();

        app.prune_room_info(&other);
        assert!(app.room_info.state.is_some());
        app.prune_room_info(&key());
        assert!(app.room_info.state.is_none());
    }

    #[test]
    fn space_filter_matches_the_shared_member_search_vectors() {
        let cases: Vec<(String, String)> = serde_json::from_str(include_str!(
            "../../../../tests/fixtures/member-search.json"
        ))
        .unwrap();
        for (input, expected) in cases {
            assert_eq!(fold_match_key(&input), expected, "{input}");
        }
    }

    #[test]
    fn same_room_member_refresh_keeps_the_query_and_shows_server_matches() {
        let mut app = app();
        let mut state = room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        );
        pending(&mut state, 1);
        state.member_filter = "ada".to_owned();
        state.member_filter_editing = true;
        store_member_lines(&mut state);
        app.room_info.state = Some(state);

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 1,
            part: RoomInfoPart::Members(Ok(member_update(vec![listed_member(
                "join",
                "@ada:example.com",
                Some("Ada"),
            )]))),
        });

        let state = app.room_info.state.as_ref().unwrap();
        assert_eq!(state.member_filter, "ada");
        assert!(state.member_filter_editing);
        let lines = member_list_lines(&room(), Some(state));
        assert!(lines.contains(&"Members (1 of 1 matches shown)".to_owned()));
        assert!(lines.iter().any(|line| line.contains("@ada")));
        assert!(!lines.iter().any(|line| line.contains("@zoe")));
    }

    #[test]
    fn a_member_result_for_another_room_does_not_change_the_filter() {
        let mut app = app();
        let mut state = room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        );
        pending(&mut state, 1);
        state.member_filter = "ada".to_owned();
        store_member_lines(&mut state);
        app.room_info.state = Some(state);
        let mut other = key();
        other.room_id = "!other:example.com".to_owned();

        app.apply_room_info_outcome(RoomInfoOutcome {
            key: other,
            generation: 1,
            part: RoomInfoPart::Members(Ok(member_update(vec![listed_member(
                "join",
                "@zoe:example.com",
                Some("Zoe"),
            )]))),
        });

        let state = app.room_info.state.as_ref().unwrap();
        assert_eq!(state.member_filter, "ada");
        assert!(member_list_lines(&room(), Some(state))
            .iter()
            .any(|line| line.contains("@ada")));
        assert!(!member_list_lines(&room(), Some(state))
            .iter()
            .any(|line| line.contains("@zoe")));
    }

    #[tokio::test]
    async fn switching_the_cached_room_clears_the_member_filter() {
        let mut app = app();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);
        let mut state = room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        );
        state.member_filter = "ada".to_owned();
        state.member_filter_editing = true;
        app.room_info.state = Some(state);
        let mut other = key();
        other.room_id = "!other:example.com".to_owned();

        app.request_room_info(other.clone());

        let fresh = app.room_info.state.as_ref().unwrap();
        assert_eq!(fresh.key, other);
        assert!(fresh.member_filter.is_empty());
        assert!(!fresh.member_filter_editing);
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    #[tokio::test]
    async fn find_filters_members_and_esc_clears_before_it_closes() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![
                listed_member("join", "@ada:example.com", Some("Ada")),
                listed_member("join", "@bob:example.com", Some("Bob")),
            ],
            Some(counts(2)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.popup_scroll = 4;

        app.handle_key(ctrl('f')).await;
        assert!(app.member_filter_is_editing());
        assert_eq!(app.popup_scroll, 4);

        for ch in ['a', 'd', 'a'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::empty()))
                .await;
        }
        let lines = member_list_lines(&room(), app.room_info.state.as_ref());
        assert_eq!(lines, ["Member list: searching…"]);
        crate::ui::prepare(&mut app, Rect::new(0, 0, 120, 30));
        let popup = app.frame.popup.as_ref().expect("room info popup");
        let heading = popup
            .lines
            .iter()
            .position(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .starts_with("Member list:")
            })
            .expect("member heading");
        assert!(
            (app.popup_scroll..app.popup_scroll + popup.page_size).contains(&heading),
            "typing should bring the member section on screen"
        );
        let at_members = app.popup_scroll;

        app.handle_key(KeyEvent::from(KeyCode::Down)).await;
        assert_eq!(app.popup_scroll, at_members + 1);
        assert!(app.member_filter_is_editing());
        app.handle_key(KeyEvent::from(KeyCode::PageDown)).await;
        assert_eq!(app.popup_scroll, at_members + 9);

        app.handle_key(KeyEvent::from(KeyCode::Enter)).await;
        assert!(!app.member_filter_is_editing());
        assert_eq!(app.mode, Mode::Popup(PopupKind::RoomInfo));
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ada");
        app.handle_key(KeyEvent::from(KeyCode::Down)).await;
        assert_eq!(app.popup_scroll, at_members + 10);

        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(app.mode, Mode::Popup(PopupKind::RoomInfo));
        let lines = member_list_lines(&room(), app.room_info.state.as_ref());
        assert_eq!(lines, ["Member list: searching…"]);

        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(app.mode, Mode::Compose);
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());
    }

    #[tokio::test]
    async fn an_empty_member_filter_prompt_closes_on_esc() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);

        app.handle_key(ctrl('f')).await;
        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;

        assert_eq!(app.mode, Mode::Compose);
        assert!(!app.member_filter_is_editing());
    }

    #[tokio::test]
    async fn member_filter_follows_the_configured_find_binding() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.shortcuts.find = KeyBinding::from_spec("ctrl-g");

        app.handle_key(ctrl('f')).await;
        assert!(!app.member_filter_is_editing());

        app.handle_key(ctrl('g')).await;
        assert!(app.member_filter_is_editing());
    }

    #[tokio::test]
    async fn a_letter_bound_to_find_can_still_be_typed_into_the_filter() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.shortcuts.find = KeyBinding::from_spec("x");

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()))
            .await;
        assert!(app.member_filter_is_editing());
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()))
            .await;
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "x");
    }

    #[tokio::test]
    async fn paste_fills_an_open_member_filter_and_leaves_the_composer_alone() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@bob:example.com", Some("Bob"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.input.buffer = "keep".to_owned();

        app.handle_paste("Bob\n".to_owned());
        assert_eq!(app.input.buffer, "keep");
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());

        app.handle_key(ctrl('f')).await;
        app.handle_paste("Bo\nb".to_owned());
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "Bob");
        assert_eq!(app.input.buffer, "keep");
        assert_eq!(
            member_list_lines(&room(), app.room_info.state.as_ref()),
            ["Member list: searching…"]
        );

        app.handle_paste("y".repeat(2_000));
        assert_eq!(
            app.room_info
                .state
                .as_ref()
                .unwrap()
                .member_filter
                .chars()
                .count(),
            MEMBER_FILTER_MAX_CHARS
        );
    }

    #[tokio::test]
    async fn the_shortcuts_popup_does_not_open_the_member_filter() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::Shortcuts);

        app.handle_key(ctrl('f')).await;

        assert_eq!(app.mode, Mode::Popup(PopupKind::Shortcuts));
        assert!(!app.member_filter_is_editing());
    }

    #[tokio::test]
    async fn committing_a_member_filter_keeps_the_typed_query() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.handle_key(ctrl('f')).await;
        for ch in [' ', 'a', 'd', 'a'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::empty()))
                .await;
        }
        assert_eq!(
            member_list_lines(&room(), app.room_info.state.as_ref()),
            ["Member list: searching…"]
        );

        app.handle_key(KeyEvent::from(KeyCode::Enter)).await;
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, " ada");
        assert!(!app.member_filter_is_editing());
    }

    #[test]
    fn filtering_clamps_popup_scroll_and_leaves_a_fitting_offset() {
        let members: Vec<_> = (0..30)
            .map(|i| {
                listed_member(
                    "join",
                    &format!("@p{i}:example.com"),
                    Some(&format!("Person{i}")),
                )
            })
            .collect();
        let mut app = app();
        app.room_info.state = Some(room_info_with(members, Some(counts(30))));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let area = Rect::new(0, 0, 120, 30);

        app.popup_scroll = 10_000;
        crate::ui::prepare(&mut app, area);
        let full_max = app.popup_scroll;
        assert!(
            full_max > 1,
            "the unfiltered popup has to be able to scroll"
        );

        app.popup_scroll = 10_000;
        app.edit_member_filter(|query| query.push_str("Person0"));
        crate::ui::prepare(&mut app, area);
        let filtered_max = app.popup_scroll;
        assert!(filtered_max < full_max);

        app.popup_scroll = 1;
        crate::ui::prepare(&mut app, area);
        assert_eq!(app.popup_scroll, 1);

        let title = app.frame.popup.as_ref().unwrap().title.clone();
        assert!(title.starts_with("Room Info  filter: Person0"));
    }

    #[test]
    fn a_long_member_filter_is_truncated_in_the_title_only() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let query = "a".repeat(400);
        {
            let state = app.room_info.state.as_mut().unwrap();
            state.member_filter = query.clone();
            state.member_filter_editing = true;
            store_member_lines(state);
        }
        crate::ui::prepare(&mut app, Rect::new(0, 0, 120, 30));
        let title = &app.frame.popup.as_ref().unwrap().title;
        assert!(title.contains("..."));
        assert!(!title.contains(&query));
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, query);
    }

    #[test]
    fn a_partial_search_reports_no_matches_in_available_data() {
        let mut state = room_info_with(Vec::new(), Some(counts(412)));
        state.member_filter = "ada".to_owned();
        state.members.value.as_mut().unwrap().page.complete = false;
        store_member_lines(&mut state);
        assert!(state
            .member_lines
            .contains(&"  No matches in the available member list.".to_owned()));
    }

    #[test]
    fn room_info_titles_fit_the_inner_width() {
        use unicode_width::UnicodeWidthChar;
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        for (query, editing) in [
            (String::new(), true),
            ("a".repeat(80), true),
            ("ada".to_owned(), false),
        ] {
            {
                let state = app.room_info.state.as_mut().unwrap();
                state.member_filter.clone_from(&query);
                state.member_filter_editing = editing;
            }
            for width in [0, 1, 8, 24, 80] {
                let title = crate::ui::room_info_popup_title(&app, width);
                let columns: usize = title.chars().map(|ch| ch.width_cjk().unwrap_or(1)).sum();
                assert!(
                    columns <= width,
                    "{title:?} is {columns} columns in a width of {width}"
                );
            }
        }
    }

    #[tokio::test]
    async fn paste_outside_the_room_info_popup_reaches_the_composer() {
        let mut app = app();
        let mut state = room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        );
        state.member_filter_editing = true;
        app.room_info.state = Some(state);
        app.mode = Mode::Compose;
        app.input.buffer.clear();

        app.handle_paste("hi".to_owned());

        assert_eq!(app.input.buffer, "hi");
        assert!(!app.member_filter_is_editing());
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());
    }

    #[tokio::test]
    async fn reopening_whereami_does_not_resume_the_filter_prompt() {
        let mut app = app();
        let mut state = room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        );
        state.member_filter = "ada".to_owned();
        state.member_filter_editing = true;
        state.member_viewport.scroll = 12;
        app.room_info.state = Some(state);

        app.handle_command(crate::command::Command::Whereami).await;

        assert_eq!(app.mode, Mode::Popup(PopupKind::RoomInfo));
        assert!(!app.member_filter_is_editing());
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ada");
        assert_eq!(app.popup_scroll, 12);
        assert!(member_list_lines(&room(), app.room_info.state.as_ref())
            .iter()
            .any(|line| line.contains("@ada:example.com")));
    }

    #[tokio::test]
    async fn altgr_characters_are_typed_into_the_member_filter() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.shortcuts.message_page_down = KeyBinding::from_spec("alt-j");
        app.handle_key(ctrl('f')).await;

        app.handle_key(KeyEvent::new(KeyCode::Char('ą'), KeyModifiers::ALT))
            .await;
        app.handle_key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ))
        .await;
        app.handle_key(KeyEvent::new(
            KeyCode::Char('Ą'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ))
        .await;
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ą@Ą");

        let before = app.popup_scroll;
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT))
            .await;
        assert_eq!(app.popup_scroll, before + 8);
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ą@Ą");

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
            .await;
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ą@Ą");
    }

    #[tokio::test]
    async fn changing_rooms_while_the_popup_is_open_drops_the_prompt() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.room_info.state.as_mut().unwrap().member_filter_editing = true;
        let mut other = room();
        other.room_id = "!other:example.com".to_owned();
        other.name = Some("Other".to_owned());
        app.rooms.rooms.push(other);
        app.mode = Mode::Popup(PopupKind::RoomInfo);

        app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL))
            .await;

        assert!(!app.room_info.state.as_ref().unwrap().member_filter_editing);
        app.handle_key(ctrl('f')).await;
        assert!(!app.member_filter_is_editing());
        assert_eq!(app.mode, Mode::Popup(PopupKind::RoomInfo));
    }

    #[tokio::test]
    async fn a_configured_page_key_scrolls_while_the_filter_prompt_is_open() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.shortcuts.message_page_down = KeyBinding::from_spec("j");
        app.handle_key(ctrl('f')).await;

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()))
            .await;

        assert_eq!(app.popup_scroll, 8);
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());
        assert!(app.member_filter_is_editing());
    }

    #[tokio::test]
    async fn delete_does_not_bypass_the_backspace_shortcut() {
        let mut app = app();
        app.room_info.state = Some(room_info_with(
            vec![listed_member("join", "@ada:example.com", Some("Ada"))],
            Some(counts(1)),
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.handle_key(ctrl('f')).await;
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::empty()))
            .await;

        app.handle_key(KeyEvent::from(KeyCode::Delete)).await;
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "a");

        app.handle_key(KeyEvent::from(KeyCode::Backspace)).await;
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_filter
            .is_empty());
    }

    #[test]
    fn confirmed_absence_overrides_summary_and_never_applies_to_redacted_or_invalid_state() {
        let mut metadata = all_unknown();
        metadata.aliases.absence_confirmed_at = Some(10);
        metadata.encryption.absence_confirmed_at = Some(10);
        metadata.server_acl.absence_confirmed_at = Some(10);
        let rendered = lines(&loaded(Some(metadata.clone()), None, None));
        assert!(line(&rendered, "Canonical alias:").contains("confirmed absent"));
        assert!(!line(&rendered, "Canonical alias:").contains("#summary"));
        assert!(line(&rendered, "Encryption:").starts_with("Encryption: not encrypted"));
        assert!(line(&rendered, "Server ACL:").contains("confirmed absent"));

        metadata.encryption.redacted = Some(true);
        assert_eq!(encryption_line(&metadata), "Encryption: redacted");
        metadata.encryption.redacted = None;
        metadata.encryption.status = SnapshotStatus::Invalid;
        assert_eq!(
            encryption_line(&metadata),
            "Encryption: unavailable (malformed state)"
        );
        metadata.encryption.status = SnapshotStatus::Unknown;
        metadata.encryption.absence_confirmed_at = None;
        assert_eq!(
            encryption_line(&metadata),
            "Encryption: no encryption state cached"
        );
    }

    #[test]
    fn absence_checks_report_progress_and_failure_without_inventing_defaults() {
        let mut metadata = all_unknown();
        metadata.encryption.absence_check = Some(DetailRefreshDto {
            state: DetailRefreshState::Queued,
            ..Default::default()
        });
        let queued = encryption_line(&metadata);
        assert!(queued.contains("no encryption state cached"));
        assert!(queued.contains("refresh queued"));
        let refresh = metadata.encryption.absence_check.as_mut().unwrap();
        refresh.state = DetailRefreshState::Idle;
        refresh.failure = Some("rate_limited".to_owned());
        let failed = encryption_line(&metadata);
        assert!(failed.contains("no encryption state cached"));
        assert!(failed.contains("couldn't refresh: rate limited"));
        metadata.encryption.absence_confirmed_at = Some(10);
        let confirmed = encryption_line(&metadata);
        assert!(confirmed.contains("not encrypted"));
        assert!(confirmed.contains("couldn't refresh"));
    }

    #[test]
    fn homeserver_details_keep_scope_value_freshness_and_refresh_separate() {
        const BASE_MS: i64 = 1_762_200_000_000;
        let details: RoomHomeserverDetailsDto = serde_json::from_value(json!({
            "local_aliases": {
                "status": "partial", "aliases": ["#local:example.com"],
                "fetched_at": BASE_MS + 10_000, "expires_at": BASE_MS + 20_000,
                "refresh": {"state": "running", "failure": "timeout", "next_attempt_at": BASE_MS + 40_000}
            },
            "directory_visibility": {"status": "available", "visibility": "private"}
        }))
        .unwrap();
        let rendered = homeserver_detail_line(
            "Aliases on your homeserver",
            &details.local_aliases,
            details
                .local_aliases
                .content
                .aliases
                .as_ref()
                .map(|aliases| aliases.join(", ")),
            TimeFormat::H24,
            BASE_MS + 30_000,
        );
        for phrase in [
            "#local:example.com",
            "some entries withheld",
            "may be out of date",
            "couldn't refresh: timed out",
            "refreshing…",
            "retry no earlier than",
            "last answered 2025-11-",
        ] {
            assert!(rendered.contains(phrase), "{rendered}");
        }
        let lines = homeserver_lines(&View::Loaded(&details), TimeFormat::H24);
        assert_eq!(
            line(&lines, "Directory publication"),
            "Directory publication on your homeserver: private"
        );
        assert!(!lines.iter().any(|line| line.contains("Advertised aliases")));
    }

    #[test]
    fn homeserver_expiry_and_retry_use_unix_milliseconds_at_their_boundaries() {
        // These timestamps are the wire units documented by the API. Exercise
        // both the formatter's supplied clock and homeserver_lines' real clock.
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut details: RoomHomeserverDetailsDto = serde_json::from_value(json!({
            "local_aliases": {
                "status": "available", "aliases": [],
                "fetched_at": 1_762_200_000_000_i64, "expires_at": now_ms + 900_000,
                "refresh": {"state": "idle", "next_attempt_at": now_ms + 60_000}
            },
            "directory_visibility": {"status": "available", "visibility": "private"}
        }))
        .unwrap();
        let fresh = homeserver_lines(&View::Loaded(&details), TimeFormat::H24)[0].clone();
        assert!(!fresh.contains("may be out of date"), "{fresh}");
        assert!(fresh.contains("retry no earlier than"), "{fresh}");
        assert!(fresh.contains("last answered 2025-11-"), "{fresh}");

        details.local_aliases.expires_at = Some(now_ms - 900_000);
        details.local_aliases.refresh.next_attempt_at = Some(now_ms - 60_000);
        let stale = homeserver_lines(&View::Loaded(&details), TimeFormat::H24)[0].clone();
        assert!(stale.contains("may be out of date"), "{stale}");
        assert!(!stale.contains("retry no earlier than"), "{stale}");

        details.local_aliases.expires_at = Some(now_ms);
        details.local_aliases.refresh.next_attempt_at = Some(now_ms);
        let boundary = homeserver_detail_line(
            "Aliases",
            &details.local_aliases,
            Some("none".to_owned()),
            TimeFormat::H24,
            now_ms,
        );
        assert!(boundary.contains("may be out of date"), "{boundary}");
        assert!(!boundary.contains("retry no earlier than"), "{boundary}");
    }

    #[test]
    fn unknown_acl_hides_empty_idle_checks_but_shows_progress_failure_and_confirmation() {
        let mut metadata = all_unknown();
        assert!(server_acl_lines(&metadata).is_empty());
        metadata.server_acl.absence_check = Some(DetailRefreshDto::default());
        assert!(server_acl_lines(&metadata).is_empty());
        for state in [
            DetailRefreshState::Queued,
            DetailRefreshState::Running,
            DetailRefreshState::Unrecognized,
        ] {
            metadata.server_acl.absence_check.as_mut().unwrap().state = state;
            assert!(!server_acl_lines(&metadata).is_empty());
        }
        let check = metadata.server_acl.absence_check.as_mut().unwrap();
        check.state = DetailRefreshState::Idle;
        check.failure = Some("timeout".to_owned());
        assert!(server_acl_lines(&metadata)[0].contains("couldn't refresh: timed out"));
        metadata.server_acl.absence_check = Some(DetailRefreshDto::default());
        metadata.server_acl.absence_confirmed_at = Some(1_762_200_000_000);
        assert!(server_acl_lines(&metadata)[0].contains("confirmed absent"));
        metadata.server_acl.absence_confirmed_at = None;
        metadata.server_acl.redacted = Some(true);
        assert_eq!(server_acl_lines(&metadata), ["Server ACL: redacted"]);
    }

    #[tokio::test]
    async fn partial_homeserver_responses_preserve_the_available_half() {
        let (client, server) = stub_axon(1, |_| {
            json!({"data": {
                "local_aliases": {"status": "available", "aliases": ["#local:example.com"]}
            }})
            .to_string()
        })
        .await;
        let details = client
            .room_homeserver_details(Uuid::nil(), &key().room_id)
            .await
            .unwrap();
        let rendered = homeserver_lines(&View::Loaded(&details), TimeFormat::H24);
        assert_eq!(
            rendered[0],
            "Aliases on your homeserver: #local:example.com"
        );
        assert!(rendered[1].contains("unknown"));
        // The converse omission and an empty object also degrade to unknown.
        let details: RoomHomeserverDetailsDto = serde_json::from_value(json!({
            "directory_visibility": {"status": "available", "visibility": "private"}
        }))
        .unwrap();
        let rendered = homeserver_lines(&View::Loaded(&details), TimeFormat::H24);
        assert!(rendered[0].contains("unknown"));
        assert!(rendered[1].ends_with("private"));
        assert_eq!(
            serde_json::from_value::<RoomHomeserverDetailsDto>(json!({})).unwrap(),
            RoomHomeserverDetailsDto::default()
        );
        server.await.unwrap();
    }

    #[test]
    fn every_homeserver_status_has_explicit_wording_and_only_values_show_aliases() {
        for (status, phrase) in [
            ("unknown", "unknown"),
            ("available", "#local:example.com"),
            ("partial", "some entries withheld"),
            ("too_large", "answer too large"),
            ("forbidden", "refused access"),
            ("not_found", "not found"),
            ("unsupported", "does not support"),
            ("future_status", "unrecognized status"),
        ] {
            let detail: HomeserverDetailDto<crate::api::LocalAliasesContent> =
                serde_json::from_value(
                    json!({"status": status, "aliases": ["#local:example.com"]}),
                )
                .unwrap();
            let text = homeserver_detail_line(
                "Aliases",
                &detail,
                Some("#local:example.com".to_owned()),
                TimeFormat::H24,
                0,
            );
            assert!(text.contains(phrase), "{status}: {text}");
            assert_eq!(
                text.contains("#local:example.com"),
                matches!(status, "available" | "partial")
            );
        }
        let empty: HomeserverDetailDto<crate::api::LocalAliasesContent> =
            serde_json::from_value(json!({"status": "available", "aliases": []})).unwrap();
        let details = RoomHomeserverDetailsDto {
            local_aliases: empty,
            ..Default::default()
        };
        assert_eq!(
            homeserver_lines(&View::Loaded(&details), TimeFormat::H24)[0],
            "Aliases on your homeserver: none"
        );
    }

    #[tokio::test]
    async fn newer_homeserver_denials_remove_old_values_but_http_failures_retain_them() {
        let mut app = opened();
        let now = Instant::now();
        let details: RoomHomeserverDetailsDto = serde_json::from_value(json!({
            "local_aliases": {"status": "available", "aliases": ["#secret:example.com"]},
            "directory_visibility": {"status": "available", "visibility": "public"}
        }))
        .unwrap();
        settle(&mut app, RoomInfoPart::Homeserver(Ok(details)), now);
        app.note_room_details_changed(&key(), &[RoomDetailSource::HomeserverDetails], now);
        settle(
            &mut app,
            RoomInfoPart::Homeserver(Err(ReadFailure::Failed)),
            now,
        );
        let text = crate::ui::popup_room_info_lines(&app).join("\n");
        assert!(text.contains("#secret:example.com"));
        assert!(text.contains("Latest refresh failed"));
        app.refresh_room_info(now);
        let denied: RoomHomeserverDetailsDto = serde_json::from_value(json!({
            "local_aliases": {"status": "forbidden", "aliases": null},
            "directory_visibility": {"status": "not_found", "visibility": null}
        }))
        .unwrap();
        settle(&mut app, RoomInfoPart::Homeserver(Ok(denied)), now);
        let text = crate::ui::popup_room_info_lines(&app).join("\n");
        assert!(!text.contains("#secret:example.com"));
        assert!(text.contains("homeserver refused access"));
    }

    #[tokio::test]
    async fn oversized_homeserver_details_are_refused_before_decoding() {
        let (client, _server) = stub_axon(1, |_| {
            format!(r#"{{"data":{{"padding":"{}"}}}}"#, "x".repeat(256 * 1024))
        })
        .await;
        let result = client
            .room_homeserver_details(Uuid::nil(), "!room:example.com")
            .await;
        assert!(
            matches!(&result, Err(err) if err.to_string().contains("size limit")),
            "{result:?}"
        );
    }

    /// Unit tests drive real request/outcome state without depending on the
    /// scheduler delivering loopback connection failures in a particular order.
    fn wire_room_info(app: &mut App) {
        let (tx, rx) = mpsc::unbounded_channel();
        app.room_info.tx = Some(tx);
        drop(rx);
    }

    fn pending(state: &mut RoomInfoState, generation: u64) {
        for source in Source::ALL {
            state.refresh(source).request = Some(generation);
        }
    }

    fn success(source: Source) -> RoomInfoPart {
        match source {
            Source::Metadata => RoomInfoPart::Metadata(Ok(Box::default())),
            Source::Info => RoomInfoPart::Info(Ok(RoomInfoDto::default())),
            Source::Homeserver => RoomInfoPart::Homeserver(Ok(RoomHomeserverDetailsDto::default())),
            Source::Upgrade => RoomInfoPart::Upgrade(Ok(RoomUpgradeDto::default())),
            Source::Members => RoomInfoPart::Members(Ok(member_update(Vec::new()))),
        }
    }

    fn settle(app: &mut App, part: RoomInfoPart, now: Instant) {
        let source = part.source();
        let state = app.room_info.state.as_mut().unwrap();
        let generation = state
            .refresh(source)
            .request
            .expect("source has an active read");
        let key = state.key.clone();
        app.apply_room_info_outcome_at(
            RoomInfoOutcome {
                key,
                generation,
                part,
            },
            now,
        );
    }

    fn opened() -> App {
        let mut app = app();
        wire_room_info(&mut app);
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.request_room_info(key());
        app
    }

    fn settle_all(app: &mut App, now: Instant) {
        for source in Source::ALL {
            settle(app, success(source), now);
        }
    }

    fn frame(account_id: Uuid, room_id: &str, sources: Vec<RoomDetailSource>) -> LiveFrame {
        LiveFrame::RoomDetails {
            account_id,
            payload: crate::api::RoomDetailsChangedDto {
                room_id: room_id.to_owned(),
                sources,
            },
        }
    }

    fn identity_popup_text(app: &mut App) -> String {
        app.prepare_room_identity_popup(100, 15)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn identity_changes_follow_the_selected_room_and_require_review_after_replacement() {
        use crate::api::{IdentityChangeKind, RoomIdentityChange};

        let mut app = app();
        wire_room_info(&mut app);
        let now = Instant::now();
        let user = "@ada:example.com".to_owned();
        let mut change = RoomIdentityChange {
            user_id: user.clone(),
            kind: IdentityChangeKind::VerificationViolation,
            fingerprint: "first".to_owned(),
        };
        let info = |change| {
            RoomInfoPart::Info(Ok(RoomInfoDto {
                identity_changes: Some(vec![change]),
                ..Default::default()
            }))
        };
        app.poll_room_info(now);
        assert_eq!(app.room_info.reads.len(), 1);
        settle(&mut app, info(change.clone()), now);
        app.handle_command(crate::command::parse("/identity")).await;
        assert!(identity_popup_text(&mut app)
            .contains("@ada:example.com — Accept changed identity and withdraw verification"));
        assert_eq!(app.room_info.reviewed_identities, vec![change.clone()]);

        app.handle_live_frame(frame(
            Uuid::new_v4(),
            &key().room_id,
            vec![RoomDetailSource::IdentityChanges],
        ));
        assert!(
            app.room_info.reads.is_empty(),
            "another account shares the same room ID"
        );
        app.handle_live_frame(frame(
            key().account_id,
            &key().room_id,
            vec![RoomDetailSource::IdentityChanges],
        ));
        change.fingerprint = "replacement".to_owned();
        settle(&mut app, info(change.clone()), now);
        app.handle_key(KeyEvent::from(KeyCode::Enter)).await;
        assert!(!app.room_info.identity_action_inflight);
        assert!(identity_popup_text(&mut app).contains("select the current warning"));
        assert!(app
            .room_info
            .identity_popup
            .as_ref()
            .unwrap()
            .selected
            .is_none());
        assert_eq!(app.room_info.reviewed_identities[0].fingerprint, "first");
        assert_eq!(
            app.room_identity_changes().unwrap().collect::<Vec<_>>(),
            vec![&change]
        );

        app.note_room_info_reconnect(now);
        settle(
            &mut app,
            RoomInfoPart::Info(Ok(RoomInfoDto {
                identity_changes: Some(Vec::new()),
                ..Default::default()
            })),
            now,
        );
        assert_eq!(app.room_identity_changes().map(Iterator::count), Some(0));
        assert!(app.room_info.reads.is_empty());
    }

    #[tokio::test]
    async fn unknown_and_invalid_identity_entries_preserve_counts_and_stay_hidden() {
        let mut app = app();
        let mut info: RoomInfoDto = serde_json::from_value(json!({
            "member_counts": {"joined": 3, "invited": 0, "observed_at": 1},
            "identity_changes": [
                {"user_id": "@future:example.com", "kind": "future_warning", "fingerprint": "key"},
                {"user_id": "@invalid\n:example.com", "kind": "pin_violation", "fingerprint": "key"},
                {"user_id": "@peer:example.com", "kind": "pin_violation", "fingerprint": "key"}
            ]
        })).unwrap();
        assert_eq!(
            info.member_counts
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .joined,
            3
        );
        app.room_info.state = Some(loaded(None, Some(info.clone()), None));
        assert!(app.has_room_identity_changes());
        app.handle_command(crate::command::parse("/identity")).await;
        assert!(
            identity_popup_text(&mut app).contains("@peer:example.com — Accept changed identity")
        );
        assert_eq!(app.room_info.reviewed_identities.len(), 1);

        info.identity_changes.as_mut().unwrap().pop();
        app.room_info.state = Some(loaded(None, Some(info), None));
        assert!(!app.has_room_identity_changes());
        app.handle_command(crate::command::parse("/identity")).await;
        assert_eq!(
            identity_popup_text(&mut app),
            "No room identity changes need attention."
        );
        assert!(app.room_info.reviewed_identities.is_empty());
    }

    #[tokio::test]
    async fn identity_tab_completes_verbs_and_cycles_matching_room_users() {
        let mut app = app();
        let info = serde_json::from_value(json!({
            "identity_changes": [
                {"user_id": "@alice:example.com", "kind": "pin_violation", "fingerprint": "key"},
                {"user_id": "@albert:example.com", "kind": "pin_violation", "fingerprint": "key"},
                {"user_id": "@verified:example.com", "kind": "verification_violation", "fingerprint": "key"}
            ]
        })).unwrap();
        app.room_info.state = Some(loaded(None, Some(info), None));
        app.rooms
            .display_names
            .entry(key())
            .or_default()
            .insert("@verified:example.com".to_owned(), "Bob".to_owned());
        app.insert_str("/identity a");
        app.handle_key(KeyEvent::from(KeyCode::Tab)).await;
        assert_eq!(app.input.buffer, "/identity accept ");
        app.insert_str("@al");
        app.handle_key(KeyEvent::from(KeyCode::Tab)).await;
        assert_eq!(app.input.buffer, "/identity accept @albert:example.com");
        assert!(app.status.text(false).contains("Open /identity to review"));
        app.handle_key(KeyEvent::from(KeyCode::Tab)).await;
        assert_eq!(app.input.buffer, "/identity accept @alice:example.com");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT))
            .await;
        assert_eq!(app.input.buffer, "/identity accept @albert:example.com");

        app.clear_input_buffer();
        app.insert_str("/identity w");
        app.handle_key(KeyEvent::from(KeyCode::Tab)).await;
        assert_eq!(app.input.buffer, "/identity withdraw-verification ");
        app.insert_str("bob");
        app.handle_key(KeyEvent::from(KeyCode::Tab)).await;
        assert_eq!(
            app.input.buffer,
            "/identity withdraw-verification @verified:example.com"
        );
    }

    #[test]
    fn identity_banners_preserve_the_room_and_thread_title_in_a_narrow_pane() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = app();
        let account: crate::api::AccountDto = serde_json::from_value(json!({
            "account_id": key().account_id, "user_id": "@me:example.com", "state": "active",
            "own_identity_changed": true,
        }))
        .unwrap();
        app.set_accounts(vec![account]);
        let info = serde_json::from_value(json!({
            "identity_changes": [
                {"user_id": "@peer:example.com", "kind": "pin_violation", "fingerprint": "key"}
            ]
        }))
        .unwrap();
        app.room_info.state = Some(loaded(None, Some(info), None));
        app.rooms_panel_hidden = true;
        app.thread_panel = Some("$thread:example.com".to_owned());

        let mut terminal = Terminal::new(TestBackend::new(34, 20)).unwrap();
        terminal
            .draw(|frame| {
                crate::ui::prepare(&mut app, frame.area());
                crate::ui::draw(frame, &mut app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let messages = app.frame.areas.messages;
        let top = (messages.x..messages.right())
            .map(|x| buffer.cell((x, messages.y)).unwrap().symbol())
            .collect::<String>();
        assert!(top.contains("Ops  [in thread]"), "{top:?}");
    }

    #[test]
    fn own_identity_banner_only_labels_the_selected_rooms_account() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = app();
        let mut other = room();
        other.account_id = Uuid::new_v4();
        app.rooms.rooms.push(other.clone());
        app.set_accounts(serde_json::from_value(json!([
            {"account_id": key().account_id, "user_id": "@me:example.com", "state": "active", "own_identity_changed": true},
            {"account_id": other.account_id, "user_id": "@other:example.com", "state": "active"}
        ])).unwrap());
        app.rooms_panel_hidden = true;
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        for (index, expected) in [(0, true), (1, false)] {
            app.rooms.selected = Some(index);
            terminal
                .draw(|frame| {
                    crate::ui::prepare(&mut app, frame.area());
                    crate::ui::draw(frame, &mut app);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let messages = app.frame.areas.messages;
            let title = (messages.x..messages.right())
                .map(|x| buffer.cell((x, messages.y)).unwrap().symbol())
                .collect::<String>();
            assert_eq!(
                title.contains("Own identity changed /status"),
                expected,
                "{title:?}"
            );
        }
    }

    #[tokio::test]
    async fn identity_action_result_waits_for_the_originating_room() {
        let mut app = app();
        let mut other = room();
        other.room_id = "!other:example.com".to_owned();
        app.rooms.rooms.push(other);
        app.rooms.selected = Some(1);
        app.status = "Room B status".into();
        app.apply_room_identity_action(
            key(),
            Err(ApiError::Status {
                status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
                message: "identity service unavailable".to_owned(),
            }),
        );
        assert_eq!(app.status.text(false), "Room B status");

        app.room_identity_command(None);
        assert!(!identity_popup_text(&mut app).contains("Identity service unavailable"));
        app.rooms.selected = Some(0);
        app.room_identity_command(None);
        assert!(identity_popup_text(&mut app).contains("Identity service unavailable"));
        app.room_identity_command(None);
        assert!(!identity_popup_text(&mut app).contains("Identity service unavailable"));
    }

    #[tokio::test]
    async fn an_identity_action_result_waiting_behind_a_popup_is_shown_once() {
        let mut app = app();
        app.room_info.state = Some(loaded(
            None,
            Some(RoomInfoDto {
                identity_changes: Some(Vec::new()),
                ..Default::default()
            }),
            None,
        ));
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        app.apply_room_identity_action(key(), Ok(()));
        app.mode = Mode::Compose;
        app.handle_command(crate::command::parse("/identity")).await;
        assert!(identity_popup_text(&mut app).contains("Identity change acknowledged."));
        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
        app.handle_command(crate::command::parse("/identity")).await;
        assert!(!identity_popup_text(&mut app).contains("Identity change acknowledged."));
    }

    #[tokio::test]
    async fn reviewed_identity_actions_send_account_user_kind_and_fingerprint() {
        use crate::api::{IdentityChangeKind, RoomIdentityChange};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (kind, slash_action, endpoint, response, error_body, expected) in [
            (
                IdentityChangeKind::PinViolation,
                "accept",
                "accept",
                "204 No Content",
                "",
                "acknowledged",
            ),
            (
                IdentityChangeKind::VerificationViolation,
                "withdraw-verification",
                "withdraw_verification",
                "409 Conflict",
                r#"{"error":{"code":"conflict","message":"the identity warning changed; refresh room info and review it again"}}"#,
                "Review the latest warning",
            ),
            (
                IdentityChangeKind::PinViolation,
                "accept",
                "accept",
                "409 Conflict",
                r#"{"error":{"code":"conflict","message":"the account is not active or its crypto store is not ready"}}"#,
                "encryption state is still loading",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut app = app();
            app.client =
                AxonClient::new(format!("http://{}", listener.local_addr().unwrap()), None);
            let (tx, mut rx) = mpsc::unbounded_channel();
            app.set_bootstrap_sender(tx);

            let mut state = loaded(None, None, None);
            let change = RoomIdentityChange {
                user_id: "@ada:example.com".to_owned(),
                kind,
                fingerprint: "reviewed-key".to_owned(),
            };
            state.info.value = Some(RoomInfoDto {
                identity_changes: Some(vec![change]),
                ..Default::default()
            });
            app.room_info.state = Some(state);
            app.handle_command(crate::command::parse("/identity")).await;
            assert!(identity_popup_text(&mut app).contains("@ada:example.com"));
            let from_popup = expected != "encryption state is still loading";
            if from_popup {
                app.handle_key(KeyEvent::from(KeyCode::Enter)).await;
            } else {
                app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
                let command = format!("/identity {slash_action} @ada:example.com");
                app.handle_command(crate::command::parse(&command)).await;
            }
            assert!(app.room_info.identity_action_inflight);

            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let body = br#"{"fingerprint":"reviewed-key"}"#;
                while !request.ends_with(body) {
                    let mut data = [0; 1024];
                    let n = socket.read(&mut data).await.unwrap();
                    assert!(n > 0 && request.len() < 4096);
                    request.extend_from_slice(&data[..n]);
                }
                assert!(request.starts_with(
                    format!("POST /v1/accounts/{}/users/%40ada%3Aexample.com/identity/{endpoint} HTTP/1.1", key().account_id).as_bytes()
                ));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {response}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{error_body}", error_body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            };
            let (_, outcome) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(server, rx.recv())
            })
            .await
            .unwrap();
            app.handle_bootstrap_outcome(outcome.unwrap()).await;
            assert!(app.room_info.reviewed_identities.is_empty());
            assert!(app.room_info.state.as_ref().unwrap().info.refresh.dirty);
            if from_popup {
                assert_eq!(app.mode, Mode::Popup(PopupKind::RoomIdentity));
                assert!(identity_popup_text(&mut app).contains(expected));
            } else {
                assert!(app.status.text(false).contains(expected));
            }
            assert!(
                app.room_info.identity_action_result.is_none(),
                "result was already shown in the composer"
            );
        }
    }

    #[tokio::test]
    async fn a_result_settles_while_selection_temporarily_moves_away() {
        let mut app = opened();
        let now = Instant::now();
        let mut other = room();
        other.room_id = "!other:example.com".to_owned();
        app.rooms.rooms.push(other);
        app.handle_live_frame(frame(
            Uuid::nil(),
            &key().room_id,
            vec![RoomDetailSource::Metadata],
        ));
        app.rooms.selected = Some(1);
        // An invalidation during the original request must not start a follow-up
        // for an off-screen room when that request completes.
        let generation = app.room_info.generation;
        settle(&mut app, success(Source::Metadata), now);
        let state = app.room_info.state.as_ref().unwrap();
        assert!(state.metadata.refresh.request.is_none());
        assert!(state.metadata.value.is_some());
        assert_eq!(app.room_info.generation, generation);

        app.rooms.selected = Some(0);
        app.poll_room_info(now);
        assert_eq!(app.room_info.generation, generation + 1);
        settle(&mut app, success(Source::Metadata), now);
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .metadata
            .refresh
            .request
            .is_none());
    }

    #[tokio::test]
    async fn closed_ticks_preserve_failure_history_but_do_not_retry() {
        let mut app = opened();
        let now = Instant::now();
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now,
        );
        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
        let generation = app.room_info.generation;
        for seconds in [1, 60, 10000] {
            app.poll_room_info(now + Duration::from_secs(seconds));
        }
        let read = &app.room_info.state.as_ref().unwrap().metadata.refresh;
        assert_eq!(read.failures, 1);
        assert_eq!(read.retry_at, Some(now + Duration::from_secs(30)));
        assert!(!read.dirty);
        assert_eq!(app.room_info.generation, generation);

        // Explicit reopen may read immediately without forgetting earlier
        // failures; a repeated failure advances to the next backoff step.
        app.open_room_info(key());
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now,
        );
        let read = &app.room_info.state.as_ref().unwrap().metadata.refresh;
        assert_eq!(read.failures, 2);
        assert_eq!(read.retry_at, Some(now + Duration::from_secs(60)));
    }

    #[tokio::test]
    async fn member_snapshot_retry_reads_once_per_deadline_while_open() {
        let mut app = opened();
        let now = Instant::now();
        let server_at = chrono::Utc::now().timestamp_millis() + 10_000;
        let failure = || {
            let mut list = member_list(Vec::new());
            list.page.complete = false;
            list.page.snapshot.refresh = DetailRefreshDto {
                state: DetailRefreshState::Idle,
                failure: Some("timeout".into()),
                next_attempt_at: Some(server_at),
            };
            RoomInfoPart::Members(Ok(MemberUpdate::Replace(list)))
        };
        settle(&mut app, failure(), now);
        let deadline = app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .member_retry
            .as_ref()
            .unwrap()
            .local_at
            .unwrap();
        app.poll_room_info(deadline - Duration::from_millis(1));
        assert!(!app.room_info.reads.contains_key(&Source::Members));
        app.poll_room_info(deadline);
        assert!(app.room_info.reads.contains_key(&Source::Members));
        settle(&mut app, failure(), deadline);
        app.poll_room_info(deadline + Duration::from_secs(90));
        assert!(!app.room_info.reads.contains_key(&Source::Members));
    }

    #[test]
    fn refresh_keeps_the_visible_member_when_rows_above_it_change() {
        let mut app = app();
        app.mode = Mode::Popup(PopupKind::RoomInfo);
        let roster = |first| {
            (first..60)
                .map(|n| {
                    listed_member(
                        "join",
                        &format!("@member{n:02}:example.com"),
                        Some("Member"),
                    )
                })
                .collect::<Vec<_>>()
        };
        app.room_info.state = Some(with_members(roster(0), None));
        let area = Rect::new(0, 0, 120, 30);
        let rows = popup_rows(&mut app, area);
        app.popup_scroll = rows
            .iter()
            .position(|line| line.contains("@member20:"))
            .unwrap();
        crate::ui::prepare(&mut app, area);
        let previous_scroll = app.popup_scroll;

        let state = app.room_info.state.as_mut().unwrap();
        state.members.refresh.request = Some(1);
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation: 1,
            part: RoomInfoPart::Members(Ok(member_update(roster(4)))),
        });

        let rows = popup_rows(&mut app, area);
        assert!(rows[app.popup_scroll].contains("@member20:"));
        assert_eq!(app.popup_scroll, previous_scroll - 4);
    }

    #[tokio::test]
    async fn starting_members_updates_cached_not_loaded_lines() {
        let mut app = app();
        wire_room_info(&mut app);
        let mut state = loaded(None, None, None);
        store_member_lines(&mut state);
        assert_eq!(state.member_lines, ["Member list: not loaded"]);
        app.room_info.state = Some(state);
        app.request_room_info(key());
        assert!(
            crate::ui::popup_room_info_lines(&app).contains(&"Member list: loading…".to_owned())
        );
        app.cancel_room_info_refresh();
        assert!(
            crate::ui::popup_room_info_lines(&app).contains(&"Member list: not loaded".to_owned())
        );
    }

    #[tokio::test]
    async fn successful_sources_do_not_poll() {
        let mut app = opened();
        assert!(
            crate::ui::popup_room_info_lines(&app).contains(&"Member list: loading…".to_owned())
        );
        let now = Instant::now();
        settle_all(&mut app, now);
        let generation = app.room_info.generation;
        app.poll_room_info(now + Duration::from_secs(10000));
        assert_eq!(app.room_info.generation, generation);
        assert!(app.room_info.reads.is_empty());
    }

    #[tokio::test]
    async fn detail_frames_refresh_only_the_named_sources() {
        let mut app = opened();
        settle_all(&mut app, Instant::now());
        app.handle_live_frame(frame(
            Uuid::nil(),
            &key().room_id,
            vec![RoomDetailSource::Metadata, RoomDetailSource::Unrecognized],
        ));
        assert_eq!(app.room_info.reads.len(), 1);
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        app.handle_live_frame(frame(
            Uuid::nil(),
            &key().room_id,
            vec![
                RoomDetailSource::MemberCounts,
                RoomDetailSource::HomeserverDetails,
            ],
        ));
        assert_eq!(app.room_info.reads.len(), 3);
        assert!(!app.room_info.reads.contains_key(&Source::Members));
        assert!(!app.room_info.reads.contains_key(&Source::Upgrade));
    }

    #[tokio::test]
    async fn other_accounts_rooms_unknown_sources_and_closed_views_do_not_fetch() {
        let mut app = opened();
        settle_all(&mut app, Instant::now());
        let generation = app.room_info.generation;
        app.handle_live_frame(frame(
            Uuid::new_v4(),
            &key().room_id,
            vec![RoomDetailSource::Metadata],
        ));
        app.handle_live_frame(frame(
            Uuid::nil(),
            "!other:example.com",
            vec![RoomDetailSource::Metadata],
        ));
        app.handle_live_frame(frame(
            Uuid::nil(),
            &key().room_id,
            vec![RoomDetailSource::Unrecognized],
        ));
        app.mode = Mode::Compose;
        app.handle_live_frame(frame(
            Uuid::nil(),
            &key().room_id,
            vec![RoomDetailSource::Metadata],
        ));
        assert_eq!(app.room_info.generation, generation);
    }

    #[tokio::test]
    async fn invalidations_coalesce_per_source_without_waiting_for_other_reads() {
        let mut app = opened();
        let now = Instant::now();
        let initial = app.room_info.generation;
        for _ in 0..20 {
            app.handle_live_frame(frame(
                Uuid::nil(),
                &key().room_id,
                vec![RoomDetailSource::Metadata],
            ));
        }
        assert_eq!(app.room_info.generation, initial);
        settle(&mut app, success(Source::Metadata), now);
        assert_eq!(app.room_info.generation, initial + 1);
        assert!(app.room_info.reads.contains_key(&Source::Members));
        settle(&mut app, success(Source::Metadata), now);
        assert_eq!(app.room_info.generation, initial + 1);
        assert!(!app.room_info.reads.contains_key(&Source::Metadata));
    }

    #[tokio::test]
    async fn failure_backoff_is_per_source_and_frames_cannot_bypass_it() {
        let mut app = opened();
        let now = Instant::now();
        settle(
            &mut app,
            RoomInfoPart::Members(Err(ReadFailure::Failed)),
            now,
        );
        settle(&mut app, success(Source::Metadata), now);
        app.note_room_details_changed(&key(), &[RoomDetailSource::Metadata], now);
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        assert!(!app.room_info.reads.contains_key(&Source::Members));
        let mut now = now;
        for gap in [30, 60, 120, 240, 240] {
            let due = now + Duration::from_secs(gap);
            assert_eq!(
                app.room_info
                    .state
                    .as_ref()
                    .unwrap()
                    .members
                    .refresh
                    .retry_at,
                Some(due)
            );
            app.poll_room_info(due - Duration::from_millis(1));
            assert!(!app.room_info.reads.contains_key(&Source::Members));
            app.poll_room_info(due);
            assert!(app.room_info.reads.contains_key(&Source::Members));
            now = due;
            settle(
                &mut app,
                RoomInfoPart::Members(Err(ReadFailure::Failed)),
                now,
            );
        }
    }

    #[tokio::test]
    async fn metadata_notifications_respect_backoff_and_success_stops_retries() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        app.note_room_details_changed(&key(), &[RoomDetailSource::Metadata], now);
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now,
        );
        for _ in 0..10 {
            app.note_room_details_changed(&key(), &[RoomDetailSource::Metadata], now);
        }
        assert!(app.room_info.reads.is_empty());
        app.poll_room_info(now + Duration::from_secs(30));
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        settle(
            &mut app,
            success(Source::Metadata),
            now + Duration::from_secs(30),
        );
        let generation = app.room_info.generation;
        app.poll_room_info(now + Duration::from_secs(10000));
        assert_eq!(app.room_info.generation, generation);
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .metadata
            .failure
            .is_none());
    }

    #[tokio::test]
    async fn unsupported_http_reads_wait_for_invalidation_or_reopen() {
        let mut app = opened();
        let now = Instant::now();
        settle(
            &mut app,
            RoomInfoPart::Homeserver(Err(ReadFailure::Unsupported)),
            now,
        );
        let generation = app.room_info.generation;
        app.poll_room_info(now + Duration::from_secs(10000));
        assert_eq!(app.room_info.generation, generation);
        assert_eq!(
            app.room_info.state.as_ref().unwrap().homeserver.failure,
            Some(ReadFailure::Unsupported)
        );
    }

    #[tokio::test]
    async fn closing_cancels_popup_only_sources_and_rejects_late_outcomes() {
        let mut app = opened();
        let generation = app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .metadata
            .refresh
            .request
            .unwrap();
        app.handle_key(KeyEvent::from(KeyCode::Esc)).await;
        assert_eq!(app.room_info.reads.len(), 1);
        assert!(app.room_info.reads.contains_key(&Source::Info));
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation,
            part: success(Source::Metadata),
        });
        assert!(app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .metadata
            .value
            .is_none());
        let previous = app.room_info.generation;
        app.poll_room_info(Instant::now() + Duration::from_secs(10000));
        assert_eq!(app.room_info.generation, previous);
    }

    #[tokio::test]
    async fn switching_rooms_under_an_open_popup_drops_old_requests_and_filters() {
        let mut app = opened();
        let generation = app
            .room_info
            .state
            .as_ref()
            .unwrap()
            .metadata
            .refresh
            .request
            .unwrap();
        app.room_info.state.as_mut().unwrap().member_filter = "ada".to_owned();
        app.popup_scroll = 10;
        let mut other = room();
        other.account_id = Uuid::new_v4();
        app.rooms.rooms.push(other.clone());
        app.rooms.selected = Some(1);
        app.poll_room_info(Instant::now());
        app.apply_room_info_outcome(RoomInfoOutcome {
            key: key(),
            generation,
            part: success(Source::Metadata),
        });
        let state = app.room_info.state.as_ref().unwrap();
        assert_eq!(state.key, RoomKey::from(&other));
        assert!(state.metadata.value.is_none());
        assert!(state.member_filter.is_empty());
        assert_eq!(app.popup_scroll, 0);
        assert_eq!(app.room_info.reads.len(), Source::ALL.len());
    }

    #[tokio::test]
    async fn leaving_the_popup_without_esc_cancels_popup_only_reads_on_tick() {
        let mut app = opened();
        app.mode = Mode::MessageList;
        app.poll_room_info(Instant::now());
        assert_eq!(app.room_info.reads.len(), 1);
        assert!(app.room_info.reads.contains_key(&Source::Info));
        assert!(app
            .room_info
            .state
            .as_mut()
            .unwrap()
            .metadata
            .refresh
            .request
            .is_none());
    }

    #[tokio::test]
    async fn reconnect_refreshes_all_sources_and_only_once_bypasses_each_failure_window() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        app.handle_live_frame(LiveFrame::Connected);
        assert_eq!(app.room_info.reads.len(), Source::ALL.len());
        settle_all(&mut app, now);
        app.note_room_details_changed(&key(), &[RoomDetailSource::Metadata], now);
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now,
        );
        app.note_room_info_reconnect(now + Duration::from_secs(1));
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now + Duration::from_secs(1),
        );
        app.note_room_info_reconnect(now + Duration::from_secs(2));
        assert!(!app.room_info.reads.contains_key(&Source::Metadata));
        assert!(app.room_info.reads.contains_key(&Source::Info));
    }

    #[tokio::test]
    async fn explicit_refresh_bypasses_backoff_and_retains_filter_and_scroll() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        app.room_info.state.as_mut().unwrap().member_filter = "ada".to_owned();
        app.popup_scroll = 4;
        app.note_room_details_changed(&key(), &[RoomDetailSource::Metadata], now);
        settle(
            &mut app,
            RoomInfoPart::Metadata(Err(ReadFailure::Failed)),
            now,
        );
        app.refresh_lists();
        assert!(app.room_info.reads.contains_key(&Source::Metadata));
        assert_eq!(app.room_info.state.as_ref().unwrap().member_filter, "ada");
        assert_eq!(app.popup_scroll, 4);
    }

    #[tokio::test]
    async fn member_changes_debounce_without_refreshing_metadata_or_counts() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        app.note_room_details_changed(&key(), &[RoomDetailSource::Members], now);
        app.note_room_details_changed(
            &key(),
            &[RoomDetailSource::Members],
            now + Duration::from_secs(1),
        );
        app.poll_room_info(now + Duration::from_secs(2));
        assert!(app.room_info.reads.is_empty());
        app.poll_room_info(now + Duration::from_secs(3));
        assert_eq!(app.room_info.reads.len(), 1);
        assert!(app.room_info.reads.contains_key(&Source::Members));
    }

    #[tokio::test]
    async fn continuous_membership_changes_cannot_defer_the_read_past_ten_seconds() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        for second in 0..10 {
            app.note_room_details_changed(
                &key(),
                &[RoomDetailSource::Members],
                now + Duration::from_secs(second),
            );
        }
        app.poll_room_info(now + Duration::from_secs(10));
        assert!(app.room_info.reads.contains_key(&Source::Members));
    }

    #[tokio::test]
    async fn timeline_state_does_not_duplicate_metadata_or_count_notifications() {
        let mut app = opened();
        let now = Instant::now();
        settle_all(&mut app, now);
        for event in [
            "m.room.encryption",
            "m.room.power_levels",
            "m.room.member",
            "m.room.canonical_alias",
            "m.room.message",
        ] {
            app.note_room_info_timeline_event(&key(), event, now);
        }
        assert!(app.room_info.reads.is_empty());
        app.note_room_info_timeline_event(&key(), "m.room.tombstone", now);
        assert_eq!(app.room_info.reads.len(), 1);
        assert!(app.room_info.reads.contains_key(&Source::Upgrade));
        app.note_room_info_timeline_event(&key(), "m.room.redaction", now);
        app.poll_room_info(now + Duration::from_secs(2));
        assert!(!app.room_info.reads.contains_key(&Source::Members));
        assert!(!app.room_info.reads.contains_key(&Source::Metadata));
    }
}
