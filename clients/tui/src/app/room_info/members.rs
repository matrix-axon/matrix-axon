use std::collections::{HashMap, HashSet};
use std::time::Duration;

use reqwest::StatusCode;

use super::{
    format_datetime, refresh_note, ReadFailure, RoomInfoState, RoomKey, MEMBER_LIST_NOT_LOADED,
};
use crate::api::{
    ApiError, AxonClient, DetailRefreshState, HomeserverDetailStatus, MemberPower, MemberRoles,
    PrivilegedMemberPower, RoomMemberPage, RoomPageMember,
};

const PAGE_SIZE: usize = 50;
const REPLAY_PAGE_SIZE: usize = 500;
const REPLAY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub(crate) struct MemberList {
    pub(super) page: RoomMemberPage,
    followed: HashSet<String>,
    pub(super) positions: HashMap<String, usize>,
}

impl MemberList {
    pub(super) fn add_page(&mut self, mut page: RoomMemberPage) {
        if let Some(cursor) = self.page.next_cursor.take() {
            self.followed.insert(cursor);
        }
        for member in page.members.drain(..) {
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.positions.entry(member.user_id.clone())
            {
                entry.insert(self.page.members.len());
                self.page.members.push(member);
            }
        }
        page.members = std::mem::take(&mut self.page.members);
        self.page = page;
    }
}

#[derive(Debug)]
pub(crate) enum MemberUpdate {
    Replace(MemberList),
    Append(RoomMemberPage),
}

impl MemberUpdate {
    pub(super) fn apply(self, list: &mut Option<MemberList>) {
        match self {
            Self::Replace(next) => *list = Some(next),
            Self::Append(page) => {
                if let Some(list) = list {
                    list.add_page(page);
                }
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Coverage {
    status: HomeserverDetailStatus,
    fetched_at: Option<i64>,
    complete: bool,
    roles: MemberRoles,
}

impl From<&RoomMemberPage> for Coverage {
    fn from(page: &RoomMemberPage) -> Self {
        Self {
            status: page.snapshot.status,
            fetched_at: page.snapshot.fetched_at,
            complete: page.complete,
            roles: page.roles,
        }
    }
}

struct NextPage {
    cursor: String,
    followed: HashSet<String>,
    coverage: Coverage,
}

pub(super) struct MemberRead {
    target: usize,
    next: Option<NextPage>,
}

impl MemberRead {
    pub(super) fn new(list: Option<&MemberList>, append: bool) -> Self {
        let target = list.map_or(PAGE_SIZE, |list| list.page.members.len().max(PAGE_SIZE));
        let next = list.filter(|_| append).and_then(|list| {
            Some(NextPage {
                cursor: list.page.next_cursor.clone()?,
                followed: list.followed.clone(),
                coverage: Coverage::from(&list.page),
            })
        });
        Self { target, next }
    }

    pub(super) async fn run(
        self,
        client: &AxonClient,
        key: &RoomKey,
        query: &str,
    ) -> Result<MemberUpdate, ReadFailure> {
        tokio::time::timeout(REPLAY_TIMEOUT, self.read(client, key, query))
            .await
            .map_err(|_| ReadFailure::Failed)?
    }

    async fn read(
        self,
        client: &AxonClient,
        key: &RoomKey,
        query: &str,
    ) -> Result<MemberUpdate, ReadFailure> {
        if let Some(next) = self.next {
            match client
                .room_member_page(
                    key.account_id,
                    &key.room_id,
                    query,
                    Some(&next.cursor),
                    PAGE_SIZE,
                )
                .await
            {
                Ok(page) if Coverage::from(&page) == next.coverage && page.total >= self.target => {
                    check_cursor(&page, Some(&next.cursor), &next.followed)?;
                    return Ok(MemberUpdate::Append(page));
                }
                // An expired cursor or a changed snapshot needs a fresh walk.
                Ok(_) => {}
                Err(err) if rejected_cursor(&err) => {}
                Err(err) => return Err(err.into()),
            }
        }

        match replay(client, key, query, self.target).await {
            Ok(list) => Ok(MemberUpdate::Replace(list)),
            Err(WalkError::Restart) => replay(client, key, query, self.target)
                .await
                .map(MemberUpdate::Replace)
                .map_err(WalkError::failure),
            Err(err) => Err(err.failure()),
        }
    }
}

enum WalkError {
    Restart,
    Read(ReadFailure),
}

impl WalkError {
    fn failure(self) -> ReadFailure {
        match self {
            Self::Restart => ReadFailure::Failed,
            Self::Read(failure) => failure,
        }
    }
}

// Keep these messages in sync with crates/axon-api/src/routes/member_page.rs.
// The API currently uses the same bad_request code for cursor and filter errors.
fn rejected_cursor(err: &ApiError) -> bool {
    matches!(
        err,
        ApiError::Status {
            status: StatusCode::BAD_REQUEST,
            message,
        } if matches!(
            message.as_str(),
            "bad_request: invalid member cursor for this room or filter"
                | "bad_request: member cursor expired, restart paging"
        )
    )
}

async fn replay(
    client: &AxonClient,
    key: &RoomKey,
    query: &str,
    target: usize,
) -> Result<MemberList, WalkError> {
    let mut list = MemberList::default();
    // A short or shifting page may need another read. Bound the walk even
    // if the server keeps returning new cursors without adding unique rows.
    for _ in 0..target.div_ceil(REPLAY_PAGE_SIZE).saturating_add(4) {
        let cursor = list.page.next_cursor.as_deref();
        let limit = (target - list.page.members.len()).min(REPLAY_PAGE_SIZE);
        let page = client
            .room_member_page(key.account_id, &key.room_id, query, cursor, limit)
            .await
            .map_err(|err| {
                if cursor.is_some() && rejected_cursor(&err) {
                    WalkError::Restart
                } else {
                    WalkError::Read(err.into())
                }
            })?;
        check_cursor(&page, cursor, &list.followed).map_err(WalkError::Read)?;
        if cursor.is_some() && Coverage::from(&page) != Coverage::from(&list.page) {
            return Err(WalkError::Restart);
        }
        list.add_page(page);
        if list.page.next_cursor.is_none() || list.page.members.len() >= target {
            return Ok(list);
        }
    }
    Err(WalkError::Read(ReadFailure::Failed))
}

fn check_cursor(
    page: &RoomMemberPage,
    cursor: Option<&str>,
    followed: &HashSet<String>,
) -> Result<(), ReadFailure> {
    if page
        .next_cursor
        .as_ref()
        .is_some_and(|next| Some(next.as_str()) == cursor || followed.contains(next))
    {
        return Err(ReadFailure::Failed);
    }
    Ok(())
}

pub(super) fn render_member_section(state: &RoomInfoState) -> (Vec<String>, Vec<usize>) {
    let Some(list) = &state.members.value else {
        let heading = match state.members.failure {
            Some(ReadFailure::Unsupported) => "Member list: unavailable (update Axon)",
            Some(ReadFailure::Failed) => "Member list: unavailable (request failed)",
            None if state.member_search_at.is_some() => "Member list: searching…",
            None if state.members.refresh.request.is_some() => "Member list: loading…",
            None => MEMBER_LIST_NOT_LOADED,
        };
        return (vec![heading.to_owned()], Vec::new());
    };
    let page = &list.page;
    let loaded = page.members.len();
    let searching = !state.member_filter.trim().is_empty();
    let noun = if searching { "matches" } else { "members" };
    let total = page.total;
    let heading = if loaded > total {
        format!("Members ({loaded} shown, {total} available)")
    } else {
        format!("Members ({loaded} of {total} {noun} shown)")
    };
    let mut lines = vec![heading];
    let coverage = member_coverage(page);
    if state.members.failure.is_some() {
        lines.push(format!("Last reported coverage: {coverage}"));
    } else {
        lines.push(coverage);
    }
    if let Some(at) = page
        .snapshot
        .refresh
        .next_attempt_at
        .filter(|_| !page.complete)
    {
        lines.push(format!(
            "Next homeserver retry: {}",
            format_datetime(at, state.member_time_format)
        ));
    }
    if loaded == 0 {
        let empty = match (page.complete, searching) {
            (true, false) => "No current members.",
            (true, true) => "No matching members.",
            (false, false) => "No members in the available member list.",
            (false, true) => "No matches in the available member list.",
        };
        lines.push(format!("  {empty}"));
    }
    let mut starts = Vec::new();
    let mut previous_group = None;
    for member in &page.members {
        if previous_group != Some(member.membership.as_str()) {
            let label = match member.membership.as_str() {
                "join" => "Joined",
                "invite" => "Invited",
                "knock" => "Knocking",
                "ban" => "Banned",
                _ => "Other memberships",
            };
            lines.push(format!("  {label}"));
            previous_group = Some(member.membership.as_str());
        }
        starts.push(lines.len());
        lines.push(member_line(member, page.roles));
    }
    if page.next_cursor.is_some() {
        let footer = if state.member_appending {
            "Loading more members…"
        } else {
            "Scroll for more members"
        };
        lines.push(footer.to_owned());
    }
    (lines, starts)
}

fn member_coverage(page: &RoomMemberPage) -> String {
    let refresh = &page.snapshot.refresh;
    if page.complete {
        return "Full member list available.".to_owned();
    }
    if matches!(
        refresh.state,
        DetailRefreshState::Queued | DetailRefreshState::Running
    ) {
        return "Fetching the full member list…".to_owned();
    }
    format!(
        "Full member list unavailable{}",
        match page.snapshot.status {
            HomeserverDetailStatus::TooLarge => " (room too large)".to_owned(),
            HomeserverDetailStatus::Forbidden => " (homeserver denied access)".to_owned(),
            HomeserverDetailStatus::NotFound => " (room missing on homeserver)".to_owned(),
            HomeserverDetailStatus::Unsupported => " (homeserver does not support it)".to_owned(),
            _ if refresh.failure.is_some() => refresh_note(refresh),
            _ => " (no current snapshot)".to_owned(),
        }
    )
}

fn member_line(member: &RoomPageMember, roles: MemberRoles) -> String {
    let name = member
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown");
    let power = match (roles, &member.power_level) {
        (MemberRoles::Resolved, Some(MemberPower::Numeric(level))) => {
            format!("Power level {level}")
        }
        (MemberRoles::Resolved, Some(MemberPower::Privileged(PrivilegedMemberPower::Infinite))) => {
            if member.is_creator == Some(true) {
                "Creator · Power level ∞".to_owned()
            } else {
                "Power level ∞".to_owned()
            }
        }
        _ => "Power level unavailable".to_owned(),
    };
    format!("    {name}  {}  {power}", member.user_id)
}
