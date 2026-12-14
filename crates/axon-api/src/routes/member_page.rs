//! Paged, searchable membership over merged local state (ADR 0137).

use std::sync::Arc;

use axon_core::{
    member_search::fold_match_key, JobActivity, ResolvedPowerLevels, ResolvedUserLevel,
    RoomDetailJob,
};
use axon_store::{ProjectedMember, Store};
use axum::extract::State;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::dto::UserPowerLevelDto;
use crate::extract::{check_room_id, Path, Query};
use crate::response::{ApiError, ApiResponse};
use crate::room_details::{
    detail_parts, DetailRefreshDto, HomeserverDetailStatus, RoomDetailAcquirer,
};
use crate::sender::PowerLevelsSender;

const GROUPS: [&str; 4] = ["join", "invite", "knock", "ban"];
const DEFAULT_PAGE: usize = 100;
const MAX_PAGE: usize = 500;
const MAX_CURSOR_BYTES: usize = 4096;

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MemberQuery {
    /// Comma-separated subset of join, invite, knock and ban. Defaults to all four.
    membership: Option<String>,
    /// Substring of the display name or Matrix ID, ignoring case and Latin accents.
    q: Option<String>,
    /// Minimum resolved power level. Infinite levels always match.
    min_level: Option<i64>,
    /// Number of rows to return, from 1 to 500. Defaults to 100.
    #[param(minimum = 1, maximum = 500)]
    limit: Option<usize>,
    /// Opaque next_cursor from a page with the same room and filters.
    cursor: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct MemberPage {
    members: Vec<PageMember>,
    next_cursor: Option<String>,
    /// Matching members across all pages of the available data.
    total: usize,
    /// True with an available snapshot until a refresh after expiry fails.
    /// A failed refresh keeps stale rows visible unless forbidden or too large.
    complete: bool,
    snapshot: MemberSnapshot,
    roles: MemberRoles,
}

#[derive(Serialize, ToSchema)]
struct PageMember {
    user_id: String,
    membership: String,
    display_name: Option<String>,
    /// Avatar from the membership event, without a profile lookup.
    avatar_url: Option<String>,
    /// Null when roles are unavailable.
    power_level: Option<UserPowerLevelDto>,
    /// True for privileged creators. Null when roles are unavailable.
    is_creator: Option<bool>,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum MemberRoles {
    Resolved,
    Unavailable,
}

#[derive(Serialize, ToSchema)]
struct MemberSnapshot {
    status: HomeserverDetailStatus,
    fetched_at: Option<i64>,
    expires_at: Option<i64>,
    refresh: DetailRefreshDto,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Key(usize, String, String);

// A key survives removal or renaming of the boundary member. Exceptionally long
// display names must not produce URLs clients cannot send back. For those keys
// only, find the exact boundary again or require a restart if it moved.
#[derive(Serialize, Deserialize)]
enum Position {
    After(Key),
    Oversized([u8; 32]),
}

impl Key {
    fn digest(&self) -> [u8; 32] {
        Sha256::digest(serde_json::to_vec(self).expect("member key serializes")).into()
    }

    fn encode(self, scope: u64) -> String {
        let encode = |pos| {
            URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&(scope, pos)).expect("member position serializes"))
        };
        let pos = Position::After(self);
        let cursor = encode(&pos);
        match &pos {
            Position::After(key) if cursor.len() > MAX_CURSOR_BYTES => {
                encode(&Position::Oversized(key.digest()))
            }
            _ => cursor,
        }
    }
}

struct Filter {
    groups: [bool; 4],
    search: String,
    min_level: Option<i64>,
    limit: usize,
    scope: u64,
    after: Option<Position>,
}

impl Filter {
    fn new(account_id: Uuid, room_id: &str, q: MemberQuery) -> Result<Self, ApiError> {
        let limit = q.limit.unwrap_or(DEFAULT_PAGE);
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(ApiError::bad_request("limit must be between 1 and 500"));
        }
        let mut groups = [q.membership.is_none(); 4];
        if let Some(value) = q.membership {
            for group in value.split(',') {
                let i = GROUPS
                    .iter()
                    .position(|&g| g == group.trim())
                    .ok_or_else(|| {
                        ApiError::bad_request(
                            "membership must contain only join, invite, knock or ban",
                        )
                    })?;
                groups[i] = true;
            }
        }
        let search = fold_match_key(q.q.as_deref().unwrap_or_default().trim());
        // A scope tag prevents accidental reuse across rooms and filters.
        let scope = serde_json::to_vec(&(account_id, room_id, groups, &search, q.min_level))
            .expect("member scope serializes");
        let scope = u64::from_be_bytes(Sha256::digest(scope)[..8].try_into().unwrap());
        let after = if let Some(cursor) = q.cursor {
            let invalid = || ApiError::bad_request("invalid member cursor for this room or filter");
            if cursor.len() > MAX_CURSOR_BYTES {
                return Err(invalid());
            }
            let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
            let (tag, position): (u64, Position) =
                serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if tag != scope
                || matches!(&position, Position::After(Key(i, _, _)) if *i >= GROUPS.len())
            {
                return Err(invalid());
            }
            Some(position)
        } else {
            None
        };
        Ok(Self {
            groups,
            search,
            min_level: q.min_level,
            limit,
            scope,
            after,
        })
    }

    fn candidate(
        &self,
        row: ProjectedMember,
        levels: Option<&ResolvedPowerLevels>,
    ) -> Option<(Key, PageMember)> {
        let group = GROUPS.iter().position(|&g| g == row.membership)?;
        if !self.groups[group] {
            return None;
        }
        let level = levels.map(|l| l.for_user(&row.user_id));
        if matches!((level, self.min_level), (Some(ResolvedUserLevel::Int(n)), Some(min)) if n < min)
        {
            return None;
        }
        let name = row
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&row.user_id);
        let folded = fold_match_key(name);
        if !folded.contains(&self.search) && !fold_match_key(&row.user_id).contains(&self.search) {
            return None;
        }
        let key = Key(group, folded, row.user_id.clone());
        Some((
            key,
            PageMember {
                user_id: row.user_id,
                membership: row.membership,
                display_name: row.display_name,
                avatar_url: row.avatar_url,
                power_level: level.map(Into::into),
                is_creator: level.map(|n| n == ResolvedUserLevel::Infinite),
            },
        ))
    }

    fn page(
        self,
        rows: Vec<ProjectedMember>,
        levels: Option<ResolvedPowerLevels>,
        detail: Option<&axon_store::DetailRow>,
        activity: JobActivity,
    ) -> Result<MemberPage, ApiError> {
        if self.min_level.is_some() && levels.is_none() {
            return Err(ApiError::roles_unavailable());
        }
        let mut matches: Vec<_> = rows
            .into_iter()
            .filter_map(|row| self.candidate(row, levels.as_ref()))
            .collect();
        matches.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let total = matches.len();
        let start = match self.after {
            None => 0,
            Some(Position::After(key)) => matches.partition_point(|(k, _)| *k <= key),
            Some(Position::Oversized(hash)) => {
                matches
                    .iter()
                    .position(|(k, _)| k.digest() == hash)
                    .ok_or_else(|| ApiError::bad_request("member cursor expired, restart paging"))?
                    + 1
            }
        };
        let page = matches.into_iter().skip(start).take(self.limit);
        let mut members = Vec::with_capacity(page.len());
        let mut next_cursor = None;
        for (key, member) in page {
            members.push(member);
            if members.len() == self.limit && start + self.limit < total {
                next_cursor = Some(key.encode(self.scope));
            }
        }
        let (status, fetched_at, expires_at, refresh) = detail_parts(detail, activity);
        Ok(MemberPage {
            members,
            next_cursor,
            total,
            complete: status == HomeserverDetailStatus::Available && refresh.failure.is_none(),
            snapshot: MemberSnapshot {
                status,
                fetched_at,
                expires_at,
                refresh,
            },
            roles: if levels.is_some() {
                MemberRoles::Resolved
            } else {
                MemberRoles::Unavailable
            },
        })
    }
}

/// List and search room members
///
/// Returns local data immediately. A joined room with missing or expired
/// coverage queues a full snapshot unless backed off. The snapshot lasts
/// one hour and wins timestamp ties against synced membership. Departures
/// are excluded before filtering and counting. Answers over 10 MiB or
/// 20,000 entries including departures are withheld in full.
/// Ordered by membership (join, invite, knock, ban), folded display name
/// or Matrix ID, then Matrix ID. Re-read on room_details.changed source members.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/members/page",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
        MemberQuery,
    ),
    responses(
        (status = 200, description = "Matching members, snapshot coverage and role availability", body = ApiResponse<MemberPage>),
        (status = 400, description = "Invalid filter, limit, room ID or cursor", body = crate::response::ErrorResponse),
        (status = 409, description = "roles_unavailable when min_level requires unavailable levels", body = crate::response::ErrorResponse),
    ),
    tag = "rooms",
)]
pub async fn member_page(
    State(store): State<Store>,
    State(acquirer): State<Arc<dyn RoomDetailAcquirer>>,
    State(power): State<Arc<dyn PowerLevelsSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Query(q): Query<MemberQuery>,
) -> Result<ApiResponse<MemberPage>, ApiError> {
    check_room_id(&room_id)?;
    let filter = Filter::new(account_id, &room_id, q)?;
    let (listing, joined) = tokio::try_join!(
        store.member_listing(account_id, &room_id),
        store.can_read_cached_roles(account_id, &room_id)
    )?;
    let levels = if joined {
        power.cached_power_levels(account_id, &room_id).await
    } else {
        None
    };
    let detail = listing.snapshot.as_ref();
    let activity = if listing.eligible && detail.is_none_or(|row| row.due) {
        acquirer.request(account_id, &room_id, RoomDetailJob::Members);
        acquirer.activity(account_id, &room_id, RoomDetailJob::Members)
    } else {
        JobActivity::Idle
    };
    tracing::debug!(%account_id, %room_id, members = listing.members.len(), roles_available = levels.is_some(), ?activity, "read room members");
    filter
        .page(listing.members, levels, detail, activity)
        .map(ApiResponse::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(cursor: Option<String>) -> MemberQuery {
        MemberQuery {
            membership: None,
            q: None,
            min_level: None,
            limit: None,
            cursor,
        }
    }

    fn rows(n: usize) -> Vec<ProjectedMember> {
        (0..n)
            .map(|i| ProjectedMember {
                user_id: format!("@{i:04}:localhost"),
                membership: "join".into(),
                display_name: None,
                avatar_url: None,
            })
            .collect()
    }

    #[test]
    fn default_and_maximum_pages_and_scoped_cursors() {
        let account = Uuid::new_v4();
        let room = "!r:localhost";
        let first = Filter::new(account, room, query(None))
            .unwrap()
            .page(rows(600), None, None, JobActivity::Idle)
            .unwrap();
        assert_eq!(first.members.len(), 100);
        assert_eq!(first.total, 600);
        let mut next = query(first.next_cursor);
        next.limit = Some(500);
        let last = Filter::new(account, room, next)
            .unwrap()
            .page(rows(600), None, None, JobActivity::Idle)
            .unwrap();
        assert_eq!(last.members.len(), 500);
        assert_eq!(last.members[0].user_id, "@0100:localhost");
        assert!(last.next_cursor.is_none());
        let token = |account_id, room_id| {
            Filter::new(account_id, room_id, query(None))
                .unwrap()
                .page(rows(101), None, None, JobActivity::Idle)
                .unwrap()
                .next_cursor
        };
        assert!(Filter::new(Uuid::new_v4(), room, query(token(account, room))).is_err());
        assert!(Filter::new(account, "!other:localhost", query(token(account, room))).is_err());
        assert!(Filter::new(account, room, query(Some("A".repeat(MAX_CURSOR_BYTES + 1)))).is_err());
    }

    #[test]
    fn last_page_only_reserves_space_for_remaining_matches() {
        let query_page = |cursor, count| {
            Filter::new(Uuid::nil(), "!r:localhost", query(cursor))
                .unwrap()
                .page(rows(count), None, None, JobActivity::Idle)
                .unwrap()
        };
        let first = query_page(None, 101);
        let last = query_page(first.next_cursor.clone(), 101);
        assert_eq!(last.members.len(), 1);
        assert_eq!(last.members.capacity(), 1);
        assert!(last.next_cursor.is_none());

        // The last member can disappear between requests.
        let empty = query_page(first.next_cursor, 100);
        assert_eq!(empty.total, 100);
        assert_eq!(empty.members.capacity(), 0);
        assert!(empty.next_cursor.is_none());
    }

    #[test]
    fn long_names_keep_the_full_order_and_a_bounded_cursor() {
        let account = Uuid::nil();
        let room = "!r:localhost";
        let mut members = rows(2);
        for (i, m) in members.iter_mut().enumerate() {
            m.display_name = Some(format!("{}{}", "x".repeat(10000), 2 - i));
        }
        let mut q = query(None);
        q.limit = Some(1);
        let first = Filter::new(account, room, q)
            .unwrap()
            .page(members.clone(), None, None, JobActivity::Idle)
            .unwrap();
        assert_eq!(first.members[0].user_id, "@0001:localhost");
        let cursor = first.next_cursor.unwrap();
        assert!(cursor.len() <= MAX_CURSOR_BYTES);
        let next = || Filter::new(account, room, query(Some(cursor.clone()))).unwrap();
        assert!(next().page(rows(2), None, None, JobActivity::Idle).is_err());
        let last = next().page(members, None, None, JobActivity::Idle).unwrap();
        assert_eq!(last.members[0].user_id, "@0000:localhost");
    }
}
