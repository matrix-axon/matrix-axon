//! M19 room membership and moderation actions.

use std::collections::HashSet;
use std::fmt;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::api::RoomDto;
use crate::command::{JoinTarget, UserReasonCommand};

use super::{App, Mode, RoomKey, RoomTargetResolution, Status};

/// Room-list checks after a leave axon answered with a `504`, each counted
/// from the one before's scheduled time: 30 s, 90 s, 210 s and 450 s after it. The live bus
/// carries no membership change (#103), so nothing else would show the room
/// going. On prod a leave of a 36,000-member space took Synapse 194 s and its
/// retry 328 s (#743). The web client uses the same schedule
/// (`PENDING_MEMBERSHIP_REFRESH_DELAYS_MS`). A pending forget changes nothing
/// the list shows, so it only waits the schedule out.
pub(crate) const PENDING_MEMBERSHIP_CHECK_DELAYS: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
];

/// How long the last check's room-list read gets to land before a leave still
/// listed is reported as possibly failed.
pub(super) const PENDING_MEMBERSHIP_FINAL_GRACE: Duration = Duration::from_secs(30);

/// Extra room-list reads after a join whose room was not listed yet.
/// The immediate read already happened. Two more, a few seconds apart,
/// cover a quiet room that never emits a live frame. The live bus has no
/// membership event, so nothing else is guaranteed to ask for the list.
pub(crate) const JOIN_OPEN_READ_DELAYS: [Duration; 2] =
    [Duration::from_secs(2), Duration::from_secs(3)];

/// How long a join watch may run after it is armed.
///
/// The delayed reads are a few seconds apart. A room-list read may take the
/// client's read timeout, and one read can already be in flight when the
/// watch asks for the next, so the cap is those delays plus two read
/// timeouts. Past it, a list that never covers the joined account stops
/// holding the entry line.
fn join_watch_limit() -> Duration {
    JOIN_OPEN_READ_DELAYS.iter().copied().sum::<Duration>() + Duration::from_secs(60)
}

/// A leave or forget axon timed out on, which the homeserver may still finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingMembership {
    pub(crate) room_title: String,
    /// When the `504` arrived. A room-list read started earlier cannot speak
    /// for the leave.
    pub(crate) since: Instant,
    /// Checks run so far. Equal to the number of delays once the last has run
    /// and only the grace period is left.
    pub(crate) step: usize,
    pub(crate) next_check: Instant,
    /// Whether the first check has run. Before it a repeat of the same verb is
    /// not sent: the first may still be running, and on prod the retry cost
    /// Synapse more than the original. After it a deliberate retry goes out,
    /// since the `504` may have come from a proxy before axon saw the call.
    pub(crate) retryable: bool,
    /// Whether a room-list read that could speak for this room has listed it
    /// since the `504`. Only then can the window's end say it is still listed.
    pub(crate) seen_listed: bool,
}

/// One step of [`PendingMembership`]'s schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MembershipStep {
    /// A check is due. The caller asks for the read that can settle it.
    Advance,
    /// The grace period after the last check has elapsed.
    Expired,
}

impl PendingMembership {
    /// Advance one due check, or report that the grace window has elapsed.
    ///
    /// `None` when `now` is still before `next_check`. The next check is
    /// counted from the scheduled time, not the tick that noticed it, so the
    /// checks land 30/90/210/450 s after the `504`. After a long stall the
    /// overdue checks catch up one per tick. Both the membership map and the
    /// invite-reject map use this, so the two schedules cannot drift.
    pub(crate) fn advance(&mut self, now: Instant) -> Option<MembershipStep> {
        if now < self.next_check {
            return None;
        }
        if self.step >= PENDING_MEMBERSHIP_CHECK_DELAYS.len() {
            return Some(MembershipStep::Expired);
        }
        self.step += 1;
        self.retryable = true;
        self.next_check += PENDING_MEMBERSHIP_CHECK_DELAYS
            .get(self.step)
            .copied()
            .unwrap_or(PENDING_MEMBERSHIP_FINAL_GRACE);
        Some(MembershipStep::Advance)
    }
}

/// A join the room list has not shown yet.
///
/// The next snapshot that started after `since` and lists `target` opens
/// the room. `target` is the resolved room id after HTTP 200, or the typed
/// id or alias after a 504. A snapshot that started earlier cannot speak
/// for the join, and a failed read is not a success signal.
#[derive(Debug, Clone)]
pub(crate) struct PendingJoinOpen {
    pub(crate) account_id: Uuid,
    pub(crate) target: String,
    /// Selected room when the watch was armed.
    pub(crate) anchor: Option<RoomKey>,
    /// `App::room_choice` when the watch was armed.
    pub(crate) room_choice: u64,
    pub(crate) since: Instant,
    pub(crate) reads_remaining: u8,
    pub(crate) next_read_at: Instant,
    /// When the watch gives up if no covering list has shown the room.
    /// A room that is already listed ignores this and still opens.
    pub(crate) deadline: Instant,
    /// When the latest delayed read was requested. A snapshot from before
    /// that request cannot end the watch.
    pub(crate) last_read_started: Option<Instant>,
    /// A covering snapshot listed the room. The tick opens it.
    pub(crate) ready: bool,
    /// Entry line to show once a prompt that was open at arm time ends.
    /// `None` when that line is already on screen.
    pub(crate) held_status: Option<String>,
}

/// A join that selected its room, so a later timeline failure can say both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JoinTimelineClaim {
    pub(crate) key: RoomKey,
    pub(crate) title: String,
}

/// What a room-list read covered, for judging pending leaves by it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RoomListRead {
    pub(crate) started: Instant,
    /// The account it was read for; `None` for all of them.
    pub(crate) account_filter: Option<Uuid>,
    /// Axon listed no rooms at all.
    pub(crate) empty: bool,
}

/// Why a room action failed. `timed_out` marks a `504`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoomActionFailure {
    pub(crate) message: String,
    pub(crate) timed_out: bool,
}

impl fmt::Display for RoomActionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RoomActionKind {
    Leave,
    Forget,
    Invite,
    Kick,
    Ban,
    Unban,
    Join,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingRoomAction {
    pub(crate) kind: RoomActionKind,
    pub(crate) key: RoomKey,
    pub(crate) room_title: String,
    pub(crate) user_id: Option<String>,
    pub(crate) reason: Option<String>,
    /// Federation `via` hints for [`RoomActionKind::Join`]. Empty otherwise.
    pub(crate) server_names: Vec<String>,
    /// The `/join` argument the user typed. Empty for every other action.
    /// A retry uses this, not the parsed id, so a link keeps its `via` hints.
    pub(crate) join_source: String,
}

#[derive(Debug)]
pub(crate) struct RoomActionOutcome {
    pub(crate) action: PendingRoomAction,
    pub(crate) result: Result<(), RoomActionFailure>,
}

impl RoomActionKind {
    fn present_participle(self) -> &'static str {
        match self {
            Self::Leave => "leaving",
            Self::Forget => "forgetting",
            Self::Invite => "inviting",
            Self::Kick => "kicking",
            Self::Ban => "banning",
            Self::Unban => "unbanning",
            Self::Join => "joining",
        }
    }

    fn past_tense(self) -> &'static str {
        match self {
            Self::Leave => "left",
            Self::Forget => "forgot",
            Self::Invite => "invited",
            Self::Kick => "kicked",
            Self::Ban => "banned",
            Self::Unban => "unbanned",
            Self::Join => "joined",
        }
    }

    fn command_name(self) -> &'static str {
        match self {
            Self::Leave => "leave",
            Self::Forget => "forget",
            Self::Invite => "invite",
            Self::Kick => "kick",
            Self::Ban => "ban",
            Self::Unban => "unban",
            Self::Join => "join",
        }
    }

    fn needs_confirmation(self) -> bool {
        !matches!(self, Self::Invite | Self::Join)
    }

    /// Leave and forget drop the room from the list.
    /// A join does not, and a `504` on join stays unresolved instead of
    /// becoming a pending membership (ADR 0121 is leave and forget only).
    fn removes_room_from_list(self) -> bool {
        matches!(self, Self::Leave | Self::Forget)
    }
}

impl App {
    pub(crate) fn start_leave_room(&mut self) {
        let Some(action) = self.action_for_selected_room(RoomActionKind::Leave, None, None) else {
            return;
        };
        self.request_or_perform_room_action(action);
    }

    pub(crate) fn start_forget_room(&mut self, target: Option<&str>) {
        let room = match target.filter(|target| !target.trim().is_empty()) {
            Some(target) => match self.resolve_room_target(target) {
                RoomTargetResolution::Match(index) => self.rooms.rooms.get(index).cloned(),
                RoomTargetResolution::Ambiguous(options) => {
                    self.status =
                        Status::Info(format!("room name is ambiguous: {}", options.join(", ")));
                    return;
                }
                RoomTargetResolution::Missing => {
                    self.status = Status::from(format!("room not found: {target}"));
                    return;
                }
            },
            None => self.selected_room().cloned(),
        };
        let Some(room) = room else {
            self.status = Status::from("select a room before using /forget".to_owned());
            return;
        };
        let action = action_for_room(&room, RoomActionKind::Forget, None, None);
        self.request_or_perform_room_action(action);
    }

    pub(crate) fn start_join_room(&mut self, target: JoinTarget) {
        let account_id = match self.single_account_id("/join") {
            Ok(account_id) => account_id,
            Err(message) => {
                self.status = Status::from(message);
                return;
            }
        };
        self.request_or_perform_room_action(PendingRoomAction {
            kind: RoomActionKind::Join,
            key: RoomKey {
                account_id,
                room_id: target.room_id_or_alias.clone(),
            },
            room_title: target.room_id_or_alias,
            user_id: None,
            reason: None,
            server_names: target.server_names,
            join_source: target.source,
        });
    }

    /// The account that `command`, such as `/join`, acts for.
    ///
    /// The account-panel filter wins. Otherwise the only active account, or
    /// the launch filter while the account list has not arrived. Several
    /// accounts and an empty list are both a prompt, never a guess. A launch
    /// filter whose account is already known inactive is that empty list.
    pub(super) fn single_account_id(&self, command: &str) -> Result<Uuid, String> {
        if let Some(account_id) = self.active_account_filter() {
            return Ok(account_id);
        }
        match self.accounts.accounts.as_slice() {
            [only] => Ok(only.account_id),
            [] => self
                .launch_filter_before_accounts_arrive()
                .ok_or_else(|| format!("log in before using {command}")),
            _ => Err(format!(
                "choose an account with /account before using {command}"
            )),
        }
    }

    /// `--account-id` stands in only until `GET /v1/accounts` arrives.
    ///
    /// An empty visible list with that id already in `inactive_ids`, or any
    /// arrived list that left no active row, is "log in", not a join.
    fn launch_filter_before_accounts_arrive(&self) -> Option<Uuid> {
        match self.account_filter {
            Some(account_id)
                if self.accounts.client_visible.is_empty()
                    && !self.accounts.inactive_ids.contains(&account_id) =>
            {
                Some(account_id)
            }
            _ => None,
        }
    }

    pub(crate) fn start_invite_user(&mut self, user_id: &str) {
        let Some(action) =
            self.action_for_selected_room(RoomActionKind::Invite, Some(user_id), None)
        else {
            return;
        };
        self.request_or_perform_room_action(action);
    }

    pub(crate) fn start_kick_user(&mut self, input: UserReasonCommand) {
        self.start_moderation_action(RoomActionKind::Kick, input);
    }

    pub(crate) fn start_ban_user(&mut self, input: UserReasonCommand) {
        self.start_moderation_action(RoomActionKind::Ban, input);
    }

    pub(crate) fn start_unban_user(&mut self, input: UserReasonCommand) {
        self.start_moderation_action(RoomActionKind::Unban, input);
    }

    fn start_moderation_action(&mut self, kind: RoomActionKind, input: UserReasonCommand) {
        let Some(action) =
            self.action_for_selected_room(kind, Some(&input.user_id), input.reason.as_deref())
        else {
            return;
        };
        self.request_or_perform_room_action(action);
    }

    fn action_for_selected_room(
        &mut self,
        kind: RoomActionKind,
        user_id: Option<&str>,
        reason: Option<&str>,
    ) -> Option<PendingRoomAction> {
        let Some(room) = self.selected_room().cloned() else {
            self.status = Status::from(format!(
                "select a room before using /{}",
                kind.command_name()
            ));
            return None;
        };
        Some(action_for_room(&room, kind, user_id, reason))
    }

    pub(super) fn request_or_perform_room_action(&mut self, action: PendingRoomAction) {
        let held_back = |kind: RoomActionKind| {
            self.pending_memberships
                .get(&(action.key.clone(), kind))
                .is_some_and(|pending| !pending.retryable)
        };
        if held_back(action.kind) {
            self.status = Status::from(pending_status(action.kind, &action.room_title));
            return;
        }
        // Axon refuses a forget until the room is left, so one sent while the
        // leave is still running can only fail.
        if action.kind == RoomActionKind::Forget && held_back(RoomActionKind::Leave) {
            self.status = Status::from(format!(
                "your homeserver hasn't finished leaving {} yet, and a room can only be forgotten once it is left",
                action.room_title
            ));
            return;
        }
        if self.room_action_busy {
            self.status = Status::from("a room action is already in progress".to_owned());
            return;
        }
        // The action will run, or wait for confirmation. A late list must
        // not pull the user into the room they joined a moment ago. An
        // action that is held back or already in progress leaves the watch.
        self.pending_join_open = None;
        self.deferred_join_failure = None;
        if action.kind.needs_confirmation() {
            self.clear_input_buffer();
            self.status = Status::from(confirmation_status(&action));
            self.mode = Mode::ConfirmRoomAction { action };
        } else {
            self.perform_room_action(action);
        }
    }

    pub(crate) fn cancel_room_action_confirmation(&mut self) {
        self.mode = Mode::Compose;
        self.status = Status::Info("room action canceled".to_owned());
    }

    pub(crate) fn perform_room_action(&mut self, action: PendingRoomAction) {
        // Accepting a confirmation calls this directly. Drop a join watch
        // so that room does not open under the action just confirmed.
        self.pending_join_open = None;
        self.deferred_join_failure = None;
        self.clear_input_buffer();
        self.mode = Mode::Compose;
        let Some(tx) = self.room_action_tx.clone() else {
            return;
        };
        let status = progress_status(&action);
        self.status = Status::from(status);
        self.room_action_busy = true;
        if matches!(action.kind, RoomActionKind::Leave | RoomActionKind::Forget) {
            self.stop_typing_for_room(&action.key);
        }
        let client = self.client.clone();
        let mut task_action = action.clone();
        tokio::spawn(async move {
            let account_id = task_action.key.account_id;
            let room_id = task_action.key.room_id.clone();
            let result = match task_action.kind {
                RoomActionKind::Leave => client.leave_room(account_id, &room_id).await,
                RoomActionKind::Forget => client.forget_room(account_id, &room_id).await,
                RoomActionKind::Invite => {
                    client
                        .invite_user(
                            account_id,
                            &room_id,
                            task_action.user_id.as_deref().unwrap_or_default(),
                        )
                        .await
                }
                RoomActionKind::Kick => {
                    client
                        .kick_user(
                            account_id,
                            &room_id,
                            task_action.user_id.as_deref().unwrap_or_default(),
                            task_action.reason.as_deref(),
                        )
                        .await
                }
                RoomActionKind::Ban => {
                    client
                        .ban_user(
                            account_id,
                            &room_id,
                            task_action.user_id.as_deref().unwrap_or_default(),
                            task_action.reason.as_deref(),
                        )
                        .await
                }
                RoomActionKind::Unban => {
                    client
                        .unban_user(
                            account_id,
                            &room_id,
                            task_action.user_id.as_deref().unwrap_or_default(),
                            task_action.reason.as_deref(),
                        )
                        .await
                }
                RoomActionKind::Join => client
                    .join_room(account_id, &room_id, &task_action.server_names)
                    .await
                    .map(|resolved| {
                        task_action.key.room_id = resolved;
                    }),
            }
            .map_err(|err| RoomActionFailure {
                timed_out: err.is_gateway_timeout(),
                message: err.to_string(),
            });
            let _ = tx.send(RoomActionOutcome {
                action: task_action,
                result,
            });
        });
    }

    pub(crate) async fn handle_room_action_outcome(&mut self, outcome: RoomActionOutcome) {
        self.room_action_busy = false;
        if outcome.action.kind == RoomActionKind::Join {
            self.finish_join(outcome).await;
            return;
        }
        match outcome.result {
            Ok(()) => {
                if outcome.action.kind.removes_room_from_list() {
                    // An answer settles whatever an earlier timeout left
                    // pending: a successful forget proves the leave happened.
                    self.end_pending_memberships(&outcome.action.key);
                }
                let selected = self.selected_room().map(RoomKey::from);
                let departed_selected = selected.as_ref() == Some(&outcome.action.key);
                let refresh_warning = self.refresh_room_list().await;
                let moved = self.selected_room().map(RoomKey::from) != selected;
                if moved || (outcome.action.kind.removes_room_from_list() && departed_selected) {
                    self.sync_draft_on_room_change();
                    if self.selected_room().is_some() {
                        self.load_selected_timeline().await;
                    }
                }
                if matches!(
                    outcome.action.kind,
                    RoomActionKind::Invite
                        | RoomActionKind::Kick
                        | RoomActionKind::Ban
                        | RoomActionKind::Unban
                ) {
                    self.spawn_members_refresh(outcome.action.key.clone());
                }
                self.status = Status::from(match refresh_warning {
                    Some(err) => format!(
                        "{}; room refresh failed: {err}",
                        success_status(&outcome.action)
                    ),
                    None => success_status(&outcome.action),
                });
            }
            Err(failure) if failure.timed_out && outcome.action.kind.removes_room_from_list() => {
                // Axon stopped waiting; the homeserver has not refused.
                // Inviting a retry here is what doubled the cost on prod.
                self.begin_pending_membership(&outcome.action, Instant::now());
                self.status = Status::from(pending_status(
                    outcome.action.kind,
                    &outcome.action.room_title,
                ));
            }
            Err(err) => {
                self.status = Status::from(format!(
                    "/{} failed in {}: {err}",
                    outcome.action.kind.command_name(),
                    outcome.action.room_title
                ));
            }
        }
    }

    async fn refresh_room_list(&mut self) -> Option<String> {
        match self.client.list_rooms(self.account_filter).await {
            Ok(rooms) => {
                self.apply_room_refresh(rooms);
                None
            }
            Err(err) => Some(err.to_string()),
        }
    }

    /// A join's `200` selects the room id Axon resolved.
    /// A `504` selects only when this refresh already lists the typed target.
    /// Otherwise it says the homeserver has not answered, or that the result
    /// is unknown when the room list itself could not be read.
    /// A room missing from that refresh is watched for a few seconds
    /// ([`JOIN_OPEN_READ_DELAYS`]), and the watch ends on its own if no
    /// covering list arrives. Neither path records a pending membership.
    /// An open prompt keeps its room and its entry line until it ends.
    /// `room_title` is only status text. `key.room_id` is what was sent and
    /// what the list is searched for. For `/join` the two are the same typed
    /// id or alias; a `/space` preview join titles the room by its name.
    async fn finish_join(&mut self, outcome: RoomActionOutcome) {
        let account_id = outcome.action.key.account_id;
        let typed = outcome.action.room_title.clone();
        let resolved = outcome.action.key.room_id.clone();
        match outcome.result {
            Ok(()) => {
                let refresh_error = self.refresh_room_list().await;
                self.settle_listed_join(account_id, &resolved, &typed, refresh_error)
                    .await;
            }
            Err(failure) if failure.timed_out => {
                let refresh_error = self.refresh_room_list().await;
                self.settle_timed_out_join(
                    account_id,
                    &resolved,
                    &typed,
                    refresh_error,
                    "join",
                    Some(&outcome.action),
                )
                .await;
            }
            Err(err) => {
                self.show_join_status(format!("/join failed for {typed}: {err}"));
                self.restore_join_line_if_composer_is_empty(&outcome.action);
            }
        }
    }

    /// An inbox accept's room-list follow-up.
    ///
    /// A 200 selects the room id Axon resolved, falling back to the invite's
    /// own room id. A 504 selects that invite room id when the list already
    /// contains it, and otherwise watches the room list. The composer is left
    /// as it was: this path does not restore `/join`.
    pub(super) async fn finish_invite_accept(
        &mut self,
        account_id: Uuid,
        room_id: &str,
        title: &str,
        timed_out: bool,
    ) {
        let refresh_error = self.refresh_room_list().await;
        if !timed_out {
            self.settle_listed_join(account_id, room_id, title, refresh_error)
                .await;
            return;
        }
        self.settle_timed_out_join(account_id, room_id, title, refresh_error, "accept", None)
            .await;
    }

    /// A join or an inbox accept whose HTTP call returned 504.
    ///
    /// `lookup` is what the room list is searched for: the id or alias the
    /// join sent (what `/join` typed, or a `/space` child's room id), or the
    /// invite's room id for an accept. `title` is the text in the status
    /// line, never a lookup key: a room's display name can equal another
    /// room's alias. `restore` puts `/join` back when the composer is
    /// empty; an inbox accept passes `None` and leaves the composer alone.
    async fn settle_timed_out_join(
        &mut self,
        account_id: Uuid,
        lookup: &str,
        title: &str,
        refresh_error: Option<String>,
        result_noun: &str,
        restore: Option<&PendingRoomAction>,
    ) {
        let listed = if refresh_error.is_none() {
            self.find_joined_room(account_id, lookup)
        } else {
            None
        };
        if let Some(index) = listed {
            self.open_or_defer_joined_room(index, account_id, lookup)
                .await;
            return;
        }
        self.arm_pending_join_open(account_id, lookup);
        // A failed read is not "the homeserver has not answered":
        // the join may have landed and the list is what we lack.
        let status = match refresh_error {
            Some(err) => {
                format!(
                    "the {result_noun} result is unknown for {title}; room refresh failed: {err}"
                )
            }
            None => format!("the homeserver hasn't answered for {title}"),
        };
        self.show_join_status(status);
        if let Some(action) = restore {
            self.restore_join_line_if_composer_is_empty(action);
        }
    }

    async fn settle_listed_join(
        &mut self,
        account_id: Uuid,
        room_id: &str,
        typed: &str,
        refresh_error: Option<String>,
    ) {
        let listed = if refresh_error.is_none() {
            self.find_joined_room(account_id, room_id)
        } else {
            None
        };
        if let Some(index) = listed {
            self.open_or_defer_joined_room(index, account_id, room_id)
                .await;
            return;
        }
        let mut status = format!("joined {typed}; it isn't in the room list yet");
        if let Some(err) = refresh_error {
            status.push_str(&format!("; room refresh failed: {err}"));
        }
        self.arm_pending_join_open(account_id, room_id);
        self.show_join_status(status);
    }

    /// Select the room, unless a prompt still owns the entry line.
    /// The tick opens it once that prompt ends, if the user has not moved on.
    async fn open_or_defer_joined_room(&mut self, index: usize, account_id: Uuid, target: &str) {
        if self.prompt_owns_entry_line() {
            self.arm_pending_join_open(account_id, target);
            if let Some(pending) = &mut self.pending_join_open {
                pending.ready = true;
            }
            return;
        }
        self.open_joined_room(index).await;
    }

    /// Write `status` now, or hold it while a prompt owns the entry line.
    /// A held watch line lives on the watch. A failure has no watch.
    fn show_join_status(&mut self, status: String) {
        if self.prompt_owns_entry_line() {
            if let Some(pending) = &mut self.pending_join_open {
                pending.held_status = Some(status);
            } else {
                self.deferred_join_failure = Some(status);
            }
            return;
        }
        self.status = Status::from(status);
    }

    /// Put `/join <argument>` back so Enter retries it.
    /// The argument is what the user typed, so a link keeps its `via` hints.
    /// Text typed during the flight stays. A prompt's buffer stays too.
    fn restore_join_line_if_composer_is_empty(&mut self, action: &PendingRoomAction) {
        if self.mode == Mode::Compose && self.input.buffer.is_empty() {
            let argument = if action.join_source.is_empty() {
                action.room_title.as_str()
            } else {
                action.join_source.as_str()
            };
            self.input.buffer = format!("/join {argument}");
            self.move_cursor_to_end();
        }
    }

    /// Remember a room the join did not find in the list just read.
    /// `target` is the resolved room id after a `200`, or the id or alias
    /// the join sent after a `504`.
    fn arm_pending_join_open(&mut self, account_id: Uuid, target: &str) {
        let now = Instant::now();
        self.pending_join_open = Some(PendingJoinOpen {
            account_id,
            target: target.to_owned(),
            anchor: self.selected_room().map(RoomKey::from),
            room_choice: self.room_choice,
            since: now,
            reads_remaining: JOIN_OPEN_READ_DELAYS.len() as u8,
            next_read_at: now + JOIN_OPEN_READ_DELAYS[0],
            deadline: now + join_watch_limit(),
            last_read_started: None,
            ready: false,
            held_status: None,
        });
    }

    /// Open a joined room once a later list contains it, and ask for that
    /// list while the short watch is running. Called from the main-loop tick.
    /// Also releases a join status that was held for a prompt.
    pub(crate) async fn poll_pending_join_open(&mut self, now: Instant) {
        let superseded = self
            .pending_join_open
            .as_ref()
            .is_some_and(|pending| self.join_watch_superseded(pending));
        if superseded {
            self.pending_join_open = None;
        }
        if !self.is_mid_command() {
            if let Some(status) = self.deferred_join_failure.take() {
                self.status = Status::from(status);
            }
            if !superseded {
                if let Some(status) = self
                    .pending_join_open
                    .as_mut()
                    .and_then(|pending| pending.held_status.take())
                {
                    self.status = Status::from(status);
                }
            }
        }
        let Some(pending) = self.pending_join_open.clone() else {
            return;
        };
        if pending.ready {
            if self.is_mid_command() {
                return;
            }
            self.pending_join_open = None;
            if let Some(index) = self.find_joined_room(pending.account_id, &pending.target) {
                self.open_joined_room(index).await;
            }
            return;
        }
        // A list that never covers this account must not hold the entry line
        // open. A room already marked ready opened above and ignores this.
        if now >= pending.deadline {
            let held = self
                .pending_join_open
                .as_mut()
                .and_then(|pending| pending.held_status.take());
            self.pending_join_open = None;
            if self.deferred_join_failure.is_none() {
                self.deferred_join_failure = held;
            }
            return;
        }
        if pending.reads_remaining == 0 || now < pending.next_read_at {
            return;
        }
        let mut pending = pending;
        pending.reads_remaining -= 1;
        pending.last_read_started = Some(now);
        if pending.reads_remaining > 0 {
            let delay_index = JOIN_OPEN_READ_DELAYS.len() - usize::from(pending.reads_remaining);
            pending.next_read_at = now + JOIN_OPEN_READ_DELAYS[delay_index];
        }
        self.pending_join_open = Some(pending);
        self.request_rooms_refresh();
    }

    /// The user picked a room, or the selected room is no longer the one
    /// they were in when the join finished.
    fn join_watch_superseded(&self, pending: &PendingJoinOpen) -> bool {
        if pending.room_choice != self.room_choice {
            return true;
        }
        let Some(anchor) = &pending.anchor else {
            return false;
        };
        self.selected_room()
            .is_none_or(|room| RoomKey::from(room) != *anchor)
    }

    /// A room-list snapshot just landed. A covering read that started after
    /// the join and lists the target becomes ready to open. Once the delayed
    /// reads are spent, a covering read that still omits it ends the watch.
    pub(super) fn note_pending_join_open(&mut self, read: RoomListRead) {
        let Some(pending) = &self.pending_join_open else {
            return;
        };
        if read.started < pending.since {
            return;
        }
        if read
            .account_filter
            .is_some_and(|account_id| account_id != pending.account_id)
        {
            return;
        }
        let account_id = pending.account_id;
        let target = pending.target.clone();
        let exhausted = pending.reads_remaining == 0
            && pending
                .last_read_started
                .is_some_and(|started| read.started >= started);
        if self.find_joined_room(account_id, &target).is_some() {
            if let Some(pending) = &mut self.pending_join_open {
                pending.ready = true;
            }
            return;
        }
        if exhausted {
            self.pending_join_open = None;
        }
    }

    /// A room-list read failed. That is not evidence the join landed. End
    /// the watch only when its own delayed reads are already spent and no
    /// follow-up read is queued.
    pub(super) fn retire_pending_join_open_after_failed_read(&mut self) {
        let exhausted = self.pending_join_open.as_ref().is_some_and(|pending| {
            pending.reads_remaining == 0 && pending.last_read_started.is_some()
        });
        if exhausted && !self.rooms_fetch_again {
            self.pending_join_open = None;
        }
    }

    async fn open_joined_room(&mut self, index: usize) {
        let title = self.rooms.rooms[index].title().to_owned();
        let key = RoomKey::from(&self.rooms.rooms[index]);
        self.join_timeline_claim = Some(JoinTimelineClaim {
            key: key.clone(),
            title: title.clone(),
        });
        self.select_room_index(index).await;
        let failure = timeline_failure_detail(&self.status).map(str::to_owned);
        self.status = Status::from(match failure {
            Some(err) => format!("joined {title}; timeline load failed: {err}"),
            None => format!("joined {title}"),
        });
        // The flat list already awaited its timeline. The space tree's read
        // is still in flight, and its outcome attaches a failure to this claim.
        if !self.sidebar_timeline_in_flight_for(&key) {
            self.join_timeline_claim = None;
        }
    }

    /// Drop the claim for `key` when that room's timeline will not use it.
    pub(super) fn drop_join_timeline_claim(&mut self, key: &RoomKey) {
        if self
            .join_timeline_claim
            .as_ref()
            .is_some_and(|claim| claim.key == *key)
        {
            self.join_timeline_claim = None;
        }
    }

    /// The timeline failure for the room a join just opened, or the plain
    /// failure when this read is not that room.
    pub(super) fn consume_join_timeline_failure(&mut self, err: &str) -> String {
        let Some(claim) = self.join_timeline_claim.take() else {
            return format!("timeline load failed: {err}");
        };
        if self
            .selected_room()
            .is_some_and(|room| RoomKey::from(room) == claim.key)
        {
            format!("joined {}; timeline load failed: {err}", claim.title)
        } else {
            self.join_timeline_claim = Some(claim);
            format!("timeline load failed: {err}")
        }
    }

    /// A room this account has in the list under `target`, which is a room id
    /// or a canonical alias.
    fn find_joined_room(&self, account_id: Uuid, target: &str) -> Option<usize> {
        self.rooms.rooms.iter().position(|room| {
            room.account_id == account_id
                && (room.room_id == target || room.canonical_alias.as_deref() == Some(target))
        })
    }
}

/// The detail `load_selected_timeline` stored, when that was a failure.
fn timeline_failure_detail(status: &Status) -> Option<&str> {
    let Status::Info(message) = status else {
        return None;
    };
    message.strip_prefix("timeline load failed: ")
}

impl App {
    fn begin_pending_membership(&mut self, action: &PendingRoomAction, now: Instant) {
        self.pending_memberships.insert(
            (action.key.clone(), action.kind),
            PendingMembership {
                room_title: action.room_title.clone(),
                since: now,
                step: 0,
                next_check: now + PENDING_MEMBERSHIP_CHECK_DELAYS[0],
                retryable: false,
                seen_listed: false,
            },
        );
    }

    fn end_pending_memberships(&mut self, key: &RoomKey) {
        self.pending_memberships
            .retain(|(pending_key, _), _| pending_key != key);
    }

    /// Run the checks that are due: a pending leave asks for a room-list read,
    /// which [`Self::settle_pending_leaves`] then judges; a pending forget only
    /// counts the schedule down. Called from the main loop's tick.
    pub(crate) fn poll_pending_memberships(&mut self, now: Instant) {
        let mut refresh = false;
        let mut expired = Vec::new();
        for ((key, kind), pending) in &mut self.pending_memberships {
            match pending.advance(now) {
                Some(MembershipStep::Advance) => refresh |= *kind == RoomActionKind::Leave,
                Some(MembershipStep::Expired) => expired.push((key.clone(), *kind)),
                None => {}
            }
        }
        for (key, kind) in expired {
            let Some(pending) = self.pending_memberships.remove(&(key, kind)) else {
                continue;
            };
            // Unless a read that covered the room listed it, the window ran
            // out without evidence either way (its account filtered out or
            // logged out, or every read empty), so say nothing.
            if kind == RoomActionKind::Leave && pending.seen_listed && !self.is_mid_command() {
                self.status = Status::from(format!(
                    "{} is still listed; the leave may not have gone through, so /leave again to retry",
                    pending.room_title
                ));
            }
        }
        if refresh {
            self.request_rooms_refresh();
        }
    }

    /// End each pending leave whose room `read` no longer lists (ADR 0037
    /// drops left rooms). Only a read that covered the room counts: one for
    /// another account (judged by the filter it was read with, not the one in
    /// force now), one for a logged-out account, one started before the
    /// `504`, or one that listed no rooms at all says nothing about the leave.
    pub(super) fn settle_pending_leaves(&mut self, read: RoomListRead) {
        if self.pending_memberships.is_empty() || read.empty {
            return;
        }
        let listed: HashSet<RoomKey> = self.rooms.rooms.iter().map(RoomKey::from).collect();
        let mut settled = Vec::new();
        for ((key, kind), pending) in &mut self.pending_memberships {
            let covers = *kind == RoomActionKind::Leave
                && read.started >= pending.since
                && read
                    .account_filter
                    .is_none_or(|account_id| account_id == key.account_id)
                && !self.accounts.inactive_ids.contains(&key.account_id);
            if !covers {
                continue;
            }
            if listed.contains(key) {
                pending.seen_listed = true;
            } else {
                settled.push(((key.clone(), *kind), pending.room_title.clone()));
            }
        }
        for (entry, room_title) in settled {
            self.pending_memberships.remove(&entry);
            if !self.is_mid_command() {
                self.status = Status::from(format!("left {room_title}"));
            }
        }
    }
}

fn pending_status(kind: RoomActionKind, room_title: &str) -> String {
    match kind {
        RoomActionKind::Forget => format!(
            "your homeserver hasn't finished forgetting {room_title} yet; it will finish on its own, so there's no need to forget it again"
        ),
        _ => format!(
            "your homeserver hasn't finished leaving {room_title} yet; it will drop off the list once it has, so there's no need to leave again"
        ),
    }
}

fn action_for_room(
    room: &RoomDto,
    kind: RoomActionKind,
    user_id: Option<&str>,
    reason: Option<&str>,
) -> PendingRoomAction {
    PendingRoomAction {
        kind,
        key: RoomKey::from(room),
        room_title: room.title().to_owned(),
        user_id: user_id.map(str::to_owned),
        reason: reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned),
        server_names: Vec::new(),
        join_source: String::new(),
    }
}

fn confirmation_status(action: &PendingRoomAction) -> String {
    match action.kind {
        RoomActionKind::Leave => format!("Leave {}? [y/N]", action.room_title),
        RoomActionKind::Forget => format!("Forget {}? [y/N]", action.room_title),
        RoomActionKind::Kick => format!(
            "Kick {} from {}? [y/N]",
            action.user_id.as_deref().unwrap_or("user"),
            action.room_title
        ),
        RoomActionKind::Ban => format!(
            "Ban {} from {}? [y/N]",
            action.user_id.as_deref().unwrap_or("user"),
            action.room_title
        ),
        RoomActionKind::Unban => format!(
            "Unban {} from {}? [y/N]",
            action.user_id.as_deref().unwrap_or("user"),
            action.room_title
        ),
        RoomActionKind::Invite | RoomActionKind::Join => progress_status(action),
    }
}

fn progress_status(action: &PendingRoomAction) -> String {
    match action.user_id.as_deref() {
        Some(user_id) => format!(
            "{} {user_id} in {}...",
            action.kind.present_participle(),
            action.room_title
        ),
        None => format!(
            "{} {}...",
            action.kind.present_participle(),
            action.room_title
        ),
    }
}

fn success_status(action: &PendingRoomAction) -> String {
    match action.user_id.as_deref() {
        Some(user_id) => format!(
            "{} {user_id} in {}",
            action.kind.past_tense(),
            action.room_title
        ),
        None => format!("{} {}", action.kind.past_tense(), action.room_title),
    }
}
