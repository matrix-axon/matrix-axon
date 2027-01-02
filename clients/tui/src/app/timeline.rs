use std::collections::HashMap;
use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::api::{
    EventDto, LiveFrame, MemberDto, PortalHistory, RoomDto, SenderTrustViolationDto,
    VerificationFrame, VerificationFrameDto, VerificationFrameKind,
};
use crate::config::{DisplayOptions, MessageDensity};

use ratatui_image::Resize;

use super::relations::thread_visible;
use super::{
    collect_reactions, match_status, message_index_at_line, next_match_index,
    selected_message_target_index, App, ConnectionState, ImageState, ImageThumbRows,
    LiveFrameAction, MediaKey, RoomKey, Status, UnreadThread, UnreadThreadPreview,
    IMAGE_THUMB_ROWS,
};

pub(super) fn sort_room_timeline(events: &mut [EventDto], portal: Option<PortalHistory>) {
    match portal {
        Some(portal) => events.sort_by_key(|event| portal.position(event)),
        None => events.sort_by_key(|event| event.origin_ts),
    }
}

/// Minimum interval between background `/members` refreshes for a single room,
/// triggered by live messages from senders whose display name we don't yet know.
/// Collapses bursts of unknown senders into one fetch per room per window.
const MEMBERS_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

/// Concurrent `/members` reads, matching the media pool's shape. The per-room
/// cooldown above bounds *repeats* of one room; this bounds how many rooms are
/// in flight at once, which is what a thousand-room list needs (#189).
pub(crate) const MEMBERS_WORKERS: usize = 4;
const UNREAD_THREAD_PREVIEW_LIMIT: usize = 3;

/// One loaded event a live redaction can patch, found in a single scan.
enum RedactionTarget {
    Reaction {
        annotated: String,
        key: String,
        sender: String,
    },
    /// An `m.reaction` row that does not name its target. Not a message.
    UnparsedReaction,
    /// An `m.replace` row. Masking it leaves the original showing the edit.
    Edit {
        original_id: String,
    },
    Message,
    Absent,
}

/// Result of a background `/members` refresh ([`App::spawn_members_refresh`]),
/// drained by the main loop and applied via [`App::apply_members_outcome`].
pub(crate) struct MembersOutcome {
    pub(super) room_key: RoomKey,
    /// `None` when the read failed. The outcome is still delivered so the
    /// caller can tell "no members to name this room after" (a permanent
    /// answer) from "the request did not land" (retry after the cooldown).
    pub(super) members: Option<Vec<MemberDto>>,
}

/// A loaded timeline that missed a live redaction and is waiting on a read.
#[derive(Default)]
pub(super) struct StaleRedaction {
    /// A timeline page or single-event read is already in flight.
    inflight: bool,
    /// Another miss arrived while that read was in flight. Run once more.
    again: bool,
    /// The latest page was already applied for this mark. Further restores
    /// are single-event reads, so a target outside that page cannot spin.
    page_done: bool,
    /// Original messages whose edit was redacted. The previous body is not
    /// stored locally, so the heal copies the server row onto these ids.
    restore_events: Vec<String>,
}

fn tally_aggregate_eq(left: &crate::api::ReactionTally, right: &crate::api::ReactionTally) -> bool {
    left.count == right.count
        && left.me == right.me
        && left.senders == right.senders
        && left.my_event_ids == right.my_event_ids
}

fn reaction_maps_match(
    local: Option<&HashMap<String, crate::api::ReactionTally>>,
    server: Option<&HashMap<String, crate::api::ReactionTally>>,
) -> bool {
    match (local, server) {
        (None, None) => true,
        (None, Some(map)) | (Some(map), None) if map.is_empty() => true,
        (Some(local), Some(server)) => {
            local.len() == server.len()
                && local.iter().all(|(key, tally)| {
                    server
                        .get(key)
                        .is_some_and(|other| tally_aggregate_eq(tally, other))
                })
        }
        _ => false,
    }
}

/// Copy the server aggregate onto `local`.
///
/// Live redactions remember each sender's event ids in `sender_event_ids`,
/// which a timeline read does not carry. Replacing the map wholesale would
/// forget those ids and the next named redaction would drop the sender.
/// Ids the server dropped from `my_event_ids` are pruned; ids for a sender
/// the server still lists are kept.
fn adopt_server_reactions(
    local: &mut Option<HashMap<String, crate::api::ReactionTally>>,
    server: &Option<HashMap<String, crate::api::ReactionTally>>,
) {
    if reaction_maps_match(local.as_ref(), server.as_ref()) {
        return;
    }
    let previous = local.clone();
    *local = server.clone();
    let (Some(local_map), Some(previous)) = (local.as_mut(), previous.as_ref()) else {
        return;
    };
    for (key, tally) in local_map.iter_mut() {
        let Some(old) = previous.get(key) else {
            continue;
        };
        let mut kept = HashMap::new();
        for sender in &tally.senders {
            let Some(ids) = old.sender_event_ids.get(sender) else {
                continue;
            };
            let ids: Vec<String> = ids
                .iter()
                .filter(|id| {
                    let was_ours = old.my_event_ids.contains(*id);
                    let still_ours = tally.my_event_ids.contains(*id);
                    !was_ours || still_ours
                })
                .cloned()
                .collect();
            if !ids.is_empty() {
                kept.insert(sender.clone(), ids);
            }
        }
        tally.sender_event_ids = kept;
    }
}

/// A background read started because a live redaction could not be applied.
pub(crate) enum RedactionReconcile {
    /// Latest timeline page. `None` when the read failed.
    Page {
        room_key: RoomKey,
        events: Option<Vec<EventDto>>,
        /// Room epoch at spawn. A later clear makes this stale.
        epoch: u64,
    },
    /// One event, used while a history jump must not be replaced by the latest page.
    ///
    /// `EventDto` is large. Box it so this variant does not bloat every outcome.
    /// `get_event` uses the same read projection as the timeline, so `body` is
    /// already the latest edit that is still valid.
    Event {
        room_key: RoomKey,
        event_id: String,
        event: Option<Box<EventDto>>,
        /// Room epoch at spawn. A later clear makes this stale.
        epoch: u64,
    },
}

impl App {
    pub(crate) fn handle_live_frame(&mut self, frame: LiveFrame) -> LiveFrameAction {
        match frame {
            LiveFrame::Preferences(frame) => {
                self.apply_preferences_changed(frame);
                LiveFrameAction::None
            }
            LiveFrame::Connected => {
                self.connection_state = ConnectionState::Connected;
                if !self.is_mid_command() {
                    self.status = Status::Debug("live WebSocket connected".to_owned());
                }
                // Read-on-reconnect: the lossy bus may have dropped frames while
                // we were down, so re-read any active flow's authoritative state
                // and discover a request that arrived while we were down
                // (ADR 0028 §3).
                self.resync_active_verification();
                self.discover_incoming_verification();
                // Typing overlays are live-only and the bus is lossy: a
                // "stopped typing" frame may have been missed while down, so
                // drop stale typing rather than leave a peer "typing" forever.
                self.clear_typing_overlays();
                // Repair missed detail frames for the currently visible popup.
                self.note_room_info_reconnect(Instant::now());
                self.note_space_children_reconnect(Instant::now());
                self.note_image_packs_reconnect();
                LiveFrameAction::None
            }
            LiveFrame::Reconnecting { reason, delay } => {
                self.connection_state = ConnectionState::Reconnecting {
                    reason: reason.clone(),
                    delay,
                };
                self.clear_typing_overlays();
                if !self.is_mid_command() {
                    self.status = Status::Info(format!(
                        "live WebSocket reconnecting in {}s: {reason}",
                        delay.as_secs()
                    ));
                }
                LiveFrameAction::None
            }
            LiveFrame::Disconnected(reason) => {
                self.connection_state = ConnectionState::Disconnected(reason.clone());
                if !self.is_mid_command() {
                    self.status = Status::Debug(format!("live WebSocket disconnected: {reason}"));
                }
                LiveFrameAction::None
            }
            LiveFrame::ProtocolError(err) => {
                self.connection_state = ConnectionState::ProtocolError(err.clone());
                // Always surface parse failures — a malformed frame is a server/wire
                // bug that must not be silently hidden even during modal interactions.
                self.status = Status::Debug(format!("ignored malformed live frame: {err}"));
                LiveFrameAction::None
            }
            LiveFrame::Timeline(event) => {
                self.queue_sidebar_live_event(&event);
                self.append_live_event(*event)
            }
            LiveFrame::Verification(frame) => self.handle_verification_frame(frame),
            LiveFrame::SenderTrustViolation {
                account_id,
                payload,
            } => self.handle_sender_trust_violation(account_id, payload),
            LiveFrame::DeviceState {
                account_id,
                payload,
            } => self.handle_device_state_frame(account_id, payload),
            LiveFrame::Ephemeral {
                account_id,
                payload,
            } => {
                self.handle_ephemeral_frame(account_id, payload, std::time::Instant::now());
                LiveFrameAction::None
            }
            LiveFrame::AccountData {
                account_id,
                payload,
            } => {
                self.note_image_pack_account_data(account_id, &payload.event_type);
                self.apply_account_data_changed(account_id, payload);
                LiveFrameAction::None
            }
            LiveFrame::RoomDisplayName {
                account_id,
                payload,
            } => self.apply_title_update(
                RoomKey {
                    account_id,
                    room_id: payload.room_id,
                },
                super::rooms::TitleField::DisplayName,
                Some(payload.display_name),
            ),
            LiveFrame::PollChanged {
                account_id,
                payload,
            } => {
                let key = super::polls::PollKey {
                    room: RoomKey {
                        account_id,
                        room_id: payload.room_id,
                    },
                    event_id: payload.event_id,
                };
                self.note_poll_changed(key, Instant::now());
                LiveFrameAction::None
            }
            LiveFrame::AccountStateChanged => {
                self.request_account_refresh();
                // The account's rooms and invites come or go with it.
                self.request_quiet_rooms_refresh();
                self.request_invites_refresh();
                LiveFrameAction::None
            }
            LiveFrame::OwnIdentityChanged {
                account_id,
                changed,
            } => {
                for account in self
                    .accounts
                    .client_visible
                    .iter_mut()
                    .chain(&mut self.accounts.accounts)
                {
                    if account.account_id == account_id {
                        account.own_identity_changed = changed;
                    }
                }
                // The frame carries the alert, while the account read also
                // refreshes device verification and recovers unknown accounts.
                self.request_account_refresh();
                LiveFrameAction::None
            }
            LiveFrame::RoomDetails {
                account_id,
                payload,
            } => {
                let key = RoomKey {
                    account_id,
                    room_id: payload.room_id,
                };
                let now = Instant::now();
                self.note_room_details_changed(&key, &payload.sources, now);
                self.note_space_children_details_changed(&key, &payload.sources, now);
                self.note_image_pack_sources(account_id, &payload.sources);
                LiveFrameAction::None
            }
            LiveFrame::UnreadCounts {
                account_id,
                payload,
            } => self.apply_unread_counts(account_id, &payload),
            LiveFrame::InviteAdded(invite) => {
                self.note_invite_added(invite);
                LiveFrameAction::None
            }
            LiveFrame::InviteRemoved {
                account_id,
                room_id,
            } => {
                self.note_invite_removed(account_id, &room_id);
                LiveFrameAction::None
            }
        }
    }

    /// Apply a live `verification.*` frame to the modal. A `requested` frame for
    /// an untracked flow auto-opens the modal (ADR 0028 §2); other frames update
    /// the flow on screen when they match it.
    fn handle_verification_frame(&mut self, frame: VerificationFrame) -> LiveFrameAction {
        let VerificationFrame {
            account_id,
            kind,
            payload,
        } = frame;
        match kind {
            VerificationFrameKind::Requested => {
                let tracked = self
                    .verification
                    .as_ref()
                    .is_some_and(|flow| flow.matches(account_id, &payload.flow_id));
                let pending_outgoing = self.verification.as_ref().is_some_and(|flow| {
                    flow.is_pending_outgoing_target(
                        account_id,
                        &payload.user_id,
                        payload.device_id.as_deref(),
                    )
                });
                if tracked {
                    self.apply_verification_frame(kind, &payload);
                } else if pending_outgoing {
                    // The server may echo `verification.requested` before the
                    // start request returns its flow id. Treat it as our own
                    // in-flight request, not as unsolicited incoming work.
                } else if payload.needs_accept == Some(false) {
                    // Not a question for this client: the user accepted the
                    // request in another one, or started the verification there.
                } else if self.should_open_incoming_verification(account_id, &payload) {
                    self.open_incoming_verification(
                        account_id,
                        payload.flow_id.clone(),
                        payload.user_id.clone(),
                        payload.device_id.clone().unwrap_or_default(),
                        payload.needs_accept == Some(true),
                    );
                }
            }
            _ => {
                // Accept the frame for the tracked flow — or adopt the flow_id of
                // an outgoing flow whose `POST …/verify` response is still in
                // flight (matched on account + device).
                let applies = self.verification.as_ref().is_some_and(|flow| {
                    flow.account_id == account_id
                        && (flow.flow_id.as_deref() == Some(payload.flow_id.as_str())
                            || flow.is_pending_outgoing_device(
                                account_id,
                                payload.device_id.as_deref(),
                            ))
                });
                if applies {
                    self.apply_verification_frame(kind, &payload);
                    if kind == VerificationFrameKind::Done {
                        self.request_account_refresh();
                        self.status = Status::from("verification complete".to_owned());
                        // The at-decrypt trust snapshots don't change live, but a
                        // refresh re-reads any rows re-decrypted post-verification.
                        return LiveFrameAction::RefreshRooms;
                    }
                }
            }
        }
        LiveFrameAction::None
    }

    /// Apply a frame to the flow on screen, which it belongs to.
    fn apply_verification_frame(
        &mut self,
        kind: VerificationFrameKind,
        payload: &VerificationFrameDto,
    ) {
        let Some(flow) = self.verification.as_mut() else {
            return;
        };
        let unanswered = flow.is_unanswered();
        flow.apply_frame(kind, payload);
        if unanswered {
            self.close_if_accepted_elsewhere();
        }
    }

    /// Surface a `sender_trust.violation` overlay frame (ADR 0031): a visible
    /// alert plus a room refresh to re-read the affected sender's events.
    fn handle_sender_trust_violation(
        &mut self,
        _account_id: Uuid,
        payload: SenderTrustViolationDto,
    ) -> LiveFrameAction {
        if payload.verification_violation {
            self.status = Status::from(format!(
                "⚠ sender-trust violation: {} identity changed since it was verified",
                payload.user_id
            ));
        } else {
            self.status = Status::from(format!("sender-trust changed for {}", payload.user_id));
        }
        LiveFrameAction::RefreshRooms
    }

    fn append_live_event(&mut self, event: EventDto) -> LiveFrameAction {
        let key = RoomKey {
            account_id: event.account_id,
            room_id: event.room_id.clone(),
        };
        // Before the early returns: a metadata event or redaction still
        // refreshes an open `/whereami` when this function does not append the row.
        self.note_room_info_timeline_event(&key, &event.event_type, Instant::now());
        // A heal already in flight for this room is reading a snapshot that
        // does not include this frame. Ask it to run once more when it lands.
        self.note_redaction_heal_conflict(&key);
        // Apply title state before timeline dedup/history guards: it also affects
        // off-screen rooms and must not wait for the SDK reconciler.
        if event.state_key() == Some("") {
            let title_field = match event.event_type.as_str() {
                "m.room.name" => Some((super::rooms::TitleField::Name, "name")),
                "m.room.canonical_alias" => Some((super::rooms::TitleField::Alias, "alias")),
                _ => None,
            };
            if let Some((field, property)) = title_field {
                if let Some(content) = event.content.as_ref().filter(|content| content.is_object())
                {
                    let value = content
                        .get(property)
                        .and_then(|value| value.as_str())
                        .map(str::to_owned);
                    self.apply_title_update(key.clone(), field, value);
                }
            }
        }
        if event.event_type == "m.space.child" {
            self.invalidate_space(&key);
            self.note_space_children_link_event(&key, Instant::now());
        }
        if let Some((target_id, new_body, new_content)) = event.edit_relation() {
            if let Some(events) = self.messages.events.get_mut(&key) {
                if let Some(target) = events
                    .iter_mut()
                    .find(|item| item.event_id == target_id && item.takes_text_edits())
                {
                    target.body = Some(new_body.to_owned());
                    target.content = Some(new_content.clone());
                }
            }
            return LiveFrameAction::None;
        }
        // An edited poll has no text to fold in. The `poll.changed` that comes
        // with it has the poll read again.
        if event.is_poll_start() && event.replaced_event().is_some() {
            return LiveFrameAction::None;
        }
        // A redaction is the same shape as an edit: patch the loaded target
        // and do not append. The row would be blank, and it must not move
        // the read marker or the room badge. The patch still runs while the
        // user is in a history jump, because the target is in that slice.
        // A frame with no `content.redacts` cannot name a target. It is
        // marked stale instead of dropped with no record.
        if event.event_type == "m.room.redaction" {
            if let Some(target_id) = event.redaction_target() {
                self.apply_live_redaction(&key, &event.event_id, target_id);
                self.note_live_redaction_position(
                    &key,
                    target_id,
                    &event.event_id,
                    event.arrival_order,
                );
            } else {
                self.note_unnamed_redaction(&key);
            }
            return LiveFrameAction::None;
        }
        // Same shape as the edit branch above, and for the same reason: the
        // badge renders from the target's aggregate, not from this raw row.
        // Placed before the dedup and historical-view guards because it is
        // idempotent — a sender already in the tally is a no-op — so a repeated
        // frame cannot double-count, and a reaction arriving while the user is
        // browsing history still belongs in the tally they will scroll back to.
        // The raw row still falls through to the normal append, which
        // `should_show_event` filters out of the rendered timeline as before.
        // One scan, reused: this and the `known_room` check below both want the
        // same row. Field comparison, not `RoomKey::from(room) == key`, because
        // that allocated a room-id `String` for every room in the list, for
        // every live event (#189).
        //
        // The borrow is scoped so nothing is cloned: `own_user_id_for` returns
        // an owned id and `is_some` a bool, so the room row itself never has to
        // outlive this block or reach the `&mut self` call below.
        let (known_room, own_user_id) = {
            let live_room = self
                .rooms
                .rooms
                .iter()
                .find(|room| room.account_id == key.account_id && room.room_id == key.room_id);
            // The same resolver the local path uses, and only when this frame
            // is actually a reaction. Consulting only `own_senders` would leave
            // `me` unset for our own reaction arriving from another device
            // whenever this client has not yet seen one of its own events — the
            // case #220's root-cause fix exists to remove.
            let own_user_id = event
                .reaction_relation()
                .and(live_room)
                .and_then(|room| self.own_user_id_for(room));
            (live_room.is_some(), own_user_id)
        };
        if let Some((target_id, reaction_key)) = event.reaction_relation() {
            self.apply_remote_reaction(
                &key,
                &event.event_id,
                target_id,
                reaction_key,
                &event.sender,
                own_user_id.as_deref(),
            );
        }

        if known_room && self.is_own_membership_departure(&event, &key) {
            return LiveFrameAction::RefreshRooms;
        }
        // Votes are counted by the server and never shown, and a busy poll has
        // many, so they do not take up the loaded slice.
        if known_room && event.is_poll_response() {
            return LiveFrameAction::None;
        }
        if self
            .selected_room()
            .is_some_and(|room| RoomKey::from(room) == key)
        {
            // Don't auto-scroll when the user has jumped to a historical date;
            // a live event arriving during history browse would otherwise kick
            // the view back to today.
            let should_follow_tail = self.follows_tail();
            // Whether this event actually renders in the main timeline; a
            // hidden event (m.reaction, a state event filtered by
            // display.show_state_events) must not advance the read marker (see
            // the note_room_read call below), or it would clear a genuinely
            // unread message's badge cross-device.
            let event_shown = should_show_event(&event, &self.display);
            let should_select = self.messages.selection.is_none()
                && event_shown
                && thread_visible(
                    &event,
                    self.thread_panel.as_deref(),
                    &self.promoted_thread_events,
                );
            let event_id = event.event_id.clone();
            if self.live.pending_own_event_id.as_deref() == Some(&event_id) {
                self.live
                    .own_senders
                    .insert(event.account_id, event.sender.clone());
                self.live.pending_own_event_id = None;
            }
            self.remember_display_name_from_event(&key, &event);
            if self
                .messages
                .events
                .get(&key)
                .is_some_and(|events| events.iter().any(|e| e.event_id == event.event_id))
            {
                return LiveFrameAction::None;
            }
            // In historical view, don't append live events — they would
            // overwrite the jumped-to snapshot with today's messages.
            if self.last_jump_ts.is_some() {
                return LiveFrameAction::None;
            }
            let portal = self.messages.portal_history.get(&key).copied();
            if let Some(portal) = portal {
                if self.messages.history_cursors.contains_key(&key)
                    && self
                        .messages
                        .events
                        .get(&key)
                        .and_then(|events| events.first())
                        .is_some_and(|oldest| portal.position(&event) < portal.position(oldest))
                {
                    // An imported event below the loaded window belongs on
                    // a later scroll-back page.
                    return LiveFrameAction::None;
                }
            }
            let thread_root = event.thread_relation().map(str::to_owned);
            let should_mark_thread_unread = thread_root.as_deref().is_some_and(|_| {
                self.thread_event_counts_as_unread(&event, self.thread_panel.as_deref())
            });
            let account_id = event.account_id;
            let origin_ts = event.origin_ts;
            // Captured alongside `origin_ts` for the same reason: `event` is
            // moved into `self.messages.events` below, before the read is noted.
            let arrival_order = event.arrival_order;
            // A live message from a sender we have no name for (e.g. someone who
            // joined after the last full load) would render as a raw MXID until
            // the next room reload. Kick off a debounced /members refresh so it
            // resolves in place. Member events already seeded the map above.
            let sender_unknown = !self.display_name_known(&key, &event.sender);
            let poll_id = event.poll_id().map(str::to_owned);
            let is_poll_end = event.is_poll_end();
            if let Some(root) = thread_root.as_deref() {
                self.apply_live_thread_member(&key, root);
                if should_mark_thread_unread {
                    self.mark_thread_unread_from_event(&key, root, &event);
                }
            }
            self.messages
                .events
                .entry(key.clone())
                .or_default()
                .push(event);
            if sender_unknown {
                self.spawn_members_refresh(key.clone());
            }
            if let Some(poll_id) = poll_id {
                let poll = super::polls::PollKey {
                    room: key.clone(),
                    event_id: poll_id,
                };
                let end = is_poll_end.then(|| event_id.clone());
                self.note_live_poll_row(poll, end, Instant::now());
            }
            if let Some(events) = self.messages.events.get_mut(&key) {
                sort_room_timeline(events, portal);
            }
            if let Some(root) = thread_root.as_deref() {
                // If the thread panel is not open for this root, promote the
                // new event so it appears in the main timeline. This ensures
                // the user sees new thread replies even when the panel is closed.
                if self.thread_panel.as_deref() != Some(root) {
                    self.promoted_thread_events.insert(event_id.clone());
                    self.spawn_live_thread_root_fetch(account_id, &key, root);
                }
            }
            if should_follow_tail {
                self.messages.scroll = usize::MAX;
            }
            // The room is on screen, so a *shown* live event counts as read —
            // the same rule that keeps its unread badge clear below (M12). A
            // hidden event (reaction, filtered state) advances nothing the user
            // can see, so it must not move the cross-device marker, and for the
            // same reason it is not a receipt target either (ADR 0089).
            if event_shown {
                self.note_room_read(
                    key.clone(),
                    super::read_markers::ReadMarker {
                        event_id: event_id.clone(),
                        origin_ts,
                    },
                    Some(super::read_markers::ReceiptTarget {
                        event_id: event_id.clone(),
                        arrival_order,
                    }),
                );
            }
            if should_select {
                self.messages.selection = Some(event_id);
            }
            self.clear_room_unread(&key);
            LiveFrameAction::None
        } else {
            // The room badge is the server's count (ADR 0115) and arrives as an
            // `unread_counts.changed` frame; only the thread badge is derived
            // from the event here.
            if let Some(root) = event.thread_relation().map(str::to_owned) {
                if self.thread_event_counts_as_unread(&event, None) {
                    self.mark_thread_unread_from_event(&key, &root, &event);
                }
            }
            if known_room {
                LiveFrameAction::None
            } else {
                LiveFrameAction::RefreshRooms
            }
        }
    }

    fn is_own_membership_departure(&self, event: &EventDto, key: &RoomKey) -> bool {
        if !matches!(event.membership_change().as_deref(), Some("leave" | "ban")) {
            return false;
        }
        let Some(state_key) = event.state_key() else {
            return false;
        };
        self.rooms
            .rooms
            .iter()
            .find(|room| RoomKey::from(*room) == *key)
            .and_then(|room| room.account_user_id.as_deref())
            == Some(state_key)
    }

    /// Patch a loaded target for one live `m.room.redaction` and leave the
    /// redaction itself out of the slice.
    ///
    /// One scan classifies the loaded row. A reaction withdraws that sender
    /// and stays in the slice. An edit is removed and the original is
    /// refetched: the previous body is not stored on the TUI event, so masking
    /// the edit row would leave the edited text in place. Anything else loaded
    /// under the target id is masked the way a timeline read masks a redacted
    /// event. A target that names nothing loaded may still be an edit that was
    /// folded into the original; the room is marked stale so a read can heal it.
    fn apply_live_redaction(&mut self, room: &RoomKey, redaction_event_id: &str, target_id: &str) {
        match self.classify_redaction_target(room, target_id) {
            RedactionTarget::Reaction {
                annotated,
                key,
                sender,
            } => {
                self.withdraw_loaded_reaction(room, &annotated, &key, target_id, Some(&sender));
            }
            RedactionTarget::UnparsedReaction => {
                // Leave the row in place. Only a tally that recorded the id changes.
                let _ = self.withdraw_own_recorded_reaction(room, target_id);
            }
            RedactionTarget::Edit { original_id } => {
                self.discard_redacted_edit(room, target_id, redaction_event_id);
                self.note_stale_redaction(room, Some(original_id), false);
            }
            RedactionTarget::Message => {
                self.mask_redacted_message(room, target_id, redaction_event_id);
            }
            RedactionTarget::Absent => {
                if self.withdraw_own_recorded_reaction(room, target_id) {
                    return;
                }
                self.mask_redacted_message(room, target_id, redaction_event_id);
                // The collapsed timeline does not carry edit event ids, so an
                // absent target in the open room may be the edit behind the
                // text on screen. A room that is not open is replaced the
                // next time it is loaded.
                if self.timeline_is_open(room) {
                    self.note_stale_redaction(room, None, false);
                }
            }
        }
    }

    /// Record where a live redaction arrived on the message it masked, and
    /// acknowledge it if that message is on screen (#1273).
    ///
    /// A timeline read reports the same position as `redaction_arrival_order`,
    /// which [`super::read_markers::read_targets_for`] reads on the next room
    /// open; this is the live half. The redaction never becomes a row, so
    /// without it a redaction counted by a notify-all room rule is never named
    /// in a receipt. The latest arrival wins, as on a read, because a receipt
    /// for it covers every earlier redaction of the same message.
    ///
    /// Only a masked message carries the position. A withdrawn reaction and a
    /// discarded edit are other folded relations, left out of scope.
    fn note_live_redaction_position(
        &mut self,
        room: &RoomKey,
        target_id: &str,
        redaction_event_id: &str,
        arrival_order: i64,
    ) {
        // Asked before the row is borrowed: `selected_room` borrows all of
        // `self`, and the gate below only needs it as a yes or no.
        let live_view = self.last_jump_ts.is_none()
            && self
                .selected_room()
                .is_some_and(|selected| RoomKey::from(selected) == *room);
        let Some(target) = self
            .messages
            .events
            .get_mut(room)
            .and_then(|events| events.iter_mut().find(|event| event.event_id == target_id))
        else {
            return;
        };
        if !target.redacted
            || target
                .redaction_arrival_order
                .is_some_and(|known| known >= arrival_order)
        {
            return;
        }
        // Latest wins, as on a timeline read. `EventDto::mask_as_redacted`
        // keeps the first id instead, and that is deliberate: it only masks,
        // and this is the one place that also records where a redaction
        // arrived, so the two fields always describe the same redaction.
        target.redaction_event_id = Some(redaction_event_id.to_owned());
        target.redaction_arrival_order = Some(arrival_order);
        // The same gate as a live event's own read below, narrowed to the
        // main timeline: the room is on screen at the live end, and the main
        // timeline shows the message. A history jump is looking at the past
        // and claims nothing. The open thread panel showing a reply is not
        // enough: this is an unthreaded room receipt, so it may only name what
        // `read_targets_for` would, which asks `thread_visible` with no panel
        // (review).
        let on_screen = live_view
            && should_show_event(target, &self.display)
            && thread_visible(target, None, &self.promoted_thread_events)
            && thread_visible(
                target,
                self.thread_panel.as_deref(),
                &self.promoted_thread_events,
            );
        if !on_screen {
            return;
        }
        // Only the receipt moves. The cross-device marker is a display-order
        // position, and a redaction adds nothing to display, so it is handed
        // the marker it already has. A room with no marker yet is left alone
        // rather than given one at the redacted message, which may be old: the
        // marker and receipt are sent together, and opening the room writes
        // both (review on #1278).
        let Some(marker) = self.read_markers.get(room).cloned() else {
            return;
        };
        self.note_room_read(
            room.clone(),
            marker,
            Some(super::read_markers::ReceiptTarget {
                event_id: redaction_event_id.to_owned(),
                arrival_order,
            }),
        );
    }

    /// The loaded row `target_id` points at, or [`RedactionTarget::Absent`].
    fn classify_redaction_target(&self, room: &RoomKey, target_id: &str) -> RedactionTarget {
        let Some(event) = self
            .messages
            .events
            .get(room)
            .and_then(|events| events.iter().find(|event| event.event_id == target_id))
        else {
            return RedactionTarget::Absent;
        };
        if event.event_type == "m.reaction" {
            return match event.reaction_relation() {
                Some((annotated, key)) => RedactionTarget::Reaction {
                    annotated: annotated.to_owned(),
                    key: key.to_owned(),
                    sender: event.sender.clone(),
                },
                None => RedactionTarget::UnparsedReaction,
            };
        }
        if let Some((original_id, _, _)) = event.edit_relation() {
            return RedactionTarget::Edit {
                original_id: original_id.to_owned(),
            };
        }
        RedactionTarget::Message
    }

    /// Drop a redacted `m.replace` row. It is not the message the edit changed.
    ///
    /// A search hit for that same event is masked: the hit is the edit, and
    /// leaving its body would keep the replacement text after the original
    /// is restored. Timeline context drops the row so the jumped slice does
    /// not grow a tombstone.
    fn discard_redacted_edit(&mut self, room: &RoomKey, event_id: &str, redaction_event_id: &str) {
        if let Some(events) = self.messages.events.get_mut(room) {
            events.retain(|event| event.event_id != event_id);
        }
        self.reply_targets
            .remove(&(room.account_id, event_id.to_owned()));
        if let Some(search) = self.search_results.as_mut() {
            for result in &mut search.results {
                let event = &mut result.event;
                if event.account_id == room.account_id && event.event_id == event_id {
                    event.mask_as_redacted(redaction_event_id);
                }
            }
            for context in search.context_cache.values_mut() {
                context.events.retain(|event| {
                    !(event.account_id == room.account_id && event.event_id == event_id)
                });
            }
        }
    }

    /// Match a timeline read of a redacted message: the row stays, and the
    /// body, content, and reaction tally are gone. Search hits, search
    /// context, and the reply-preview cache each hold their own copy.
    pub(super) fn mask_redacted_message(
        &mut self,
        room: &RoomKey,
        event_id: &str,
        redaction_event_id: &str,
    ) {
        let mut thread_root = None;
        if let Some(events) = self.messages.events.get_mut(room) {
            if let Some(event) = events.iter_mut().find(|event| event.event_id == event_id) {
                if !event.redacted && !event.is_poll_end() {
                    thread_root = event.thread_relation().map(str::to_owned);
                }
                event.mask_as_redacted(redaction_event_id);
            }
        }
        if let Some(cached) = self
            .reply_targets
            .get_mut(&(room.account_id, event_id.to_owned()))
        {
            cached.mask_as_redacted(redaction_event_id);
        }
        if let Some(search) = self.search_results.as_mut() {
            for result in &mut search.results {
                let event = &mut result.event;
                if event.account_id == room.account_id && event.event_id == event_id {
                    event.mask_as_redacted(redaction_event_id);
                }
            }
            for context in search.context_cache.values_mut() {
                for event in &mut context.events {
                    if event.account_id == room.account_id && event.event_id == event_id {
                        event.mask_as_redacted(redaction_event_id);
                    }
                }
            }
        }
        if let Some(root) = thread_root {
            self.note_thread_member_redacted(room, &root);
        }
    }

    /// A redacted thread member no longer counts in `room_threads`.
    fn note_thread_member_redacted(&mut self, room: &RoomKey, root: &str) {
        let Some(summaries) = self.thread_summaries.get_mut(room) else {
            return;
        };
        let Some(summary) = summaries.get_mut(root) else {
            return;
        };
        summary.reply_count = summary.reply_count.saturating_sub(1);
        if summary.reply_count <= 0 {
            summaries.remove(root);
        }
    }

    /// A pre-v11 redaction often carries its target only in the top-level
    /// `redacts` field, which `/v1/ws` does not. The row is not appended.
    /// The loaded view is marked stale so the next read heals it.
    fn note_unnamed_redaction(&mut self, room: &RoomKey) {
        self.note_stale_redaction(room, None, true);
    }

    pub(super) fn note_stale_redaction(
        &mut self,
        room: &RoomKey,
        restore_event: Option<String>,
        unnamed: bool,
    ) {
        if self.display.debug && !self.is_mid_command() {
            let text = if unnamed {
                "live redaction has no content.redacts; the loaded timeline is stale until the next read"
            } else {
                "redacted edit cannot be reverted locally; the loaded timeline is stale until the next read"
            };
            self.status = Status::Debug(text.to_owned());
        }
        {
            let state = self.stale_redactions.entry(room.clone()).or_default();
            if let Some(event_id) = restore_event {
                if !state.restore_events.iter().any(|known| known == &event_id) {
                    state.restore_events.push(event_id);
                }
            }
            if state.inflight {
                state.again = true;
                return;
            }
        }
        self.spawn_redaction_heal(room);
    }

    pub(super) fn note_redaction_heal_conflict(&mut self, room: &RoomKey) {
        if let Some(state) = self.stale_redactions.get_mut(room) {
            if state.inflight {
                state.again = true;
            }
        }
    }

    /// The room the user is looking at, with rows a folded edit could have changed.
    fn timeline_is_open(&self, room: &RoomKey) -> bool {
        self.selected_room()
            .is_some_and(|selected| RoomKey::from(selected) == *room)
            && self
                .messages
                .events
                .get(room)
                .is_some_and(|events| !events.is_empty())
    }

    fn redaction_epoch(&self, room: &RoomKey) -> u64 {
        self.redaction_epochs.get(room).copied().unwrap_or(0)
    }

    /// The selected room is showing a history window. A latest-page read must
    /// not be written over that window.
    fn selected_history_jump(&self, room: &RoomKey) -> bool {
        self.last_jump_ts.is_some()
            && self
                .selected_room()
                .is_some_and(|selected| RoomKey::from(selected) == *room)
    }

    /// One coalesced read for a room. Bursts set `again` instead of starting
    /// another request. A history jump, and any original the latest page did
    /// not carry, fetches that one event so the jumped slice stays put.
    fn spawn_redaction_heal(&mut self, room: &RoomKey) {
        let Some(tx) = self.redaction_tx.clone() else {
            return;
        };
        let jump = self.selected_history_jump(room);
        let epoch = self.redaction_epoch(room);
        let Some(state) = self.stale_redactions.get_mut(room) else {
            return;
        };
        if state.inflight {
            return;
        }
        let client = self.client.clone();
        let account_id = room.account_id;
        let room_id = room.room_id.clone();
        let room_key = room.clone();
        let event_id = state.restore_events.first().cloned();
        let fetch_event = jump || state.page_done;
        if fetch_event {
            let Some(event_id) = event_id else {
                return;
            };
            state.inflight = true;
            tokio::spawn(async move {
                let event = client
                    .get_event(account_id, &event_id)
                    .await
                    .ok()
                    .map(Box::new);
                let _ = tx.send(RedactionReconcile::Event {
                    room_key,
                    event_id,
                    event,
                    epoch,
                });
            });
            return;
        }
        state.inflight = true;
        tokio::spawn(async move {
            let events = client
                .room_timeline(account_id, &room_id, None, None, super::TIMELINE_LIMIT)
                .await
                .ok()
                .map(|page| page.events);
            let _ = tx.send(RedactionReconcile::Page {
                room_key,
                events,
                epoch,
            });
        });
    }

    /// Apply a heal read. Does not move the read marker, the selection, or a
    /// history jump. A read that lands after a full timeline replace is dropped.
    pub(crate) fn apply_redaction_reconcile(&mut self, outcome: RedactionReconcile) {
        match outcome {
            RedactionReconcile::Page {
                room_key,
                events,
                epoch,
            } => {
                self.finish_redaction_page(room_key, events, epoch);
            }
            RedactionReconcile::Event {
                room_key,
                event_id,
                event,
                epoch,
            } => self.finish_redaction_event(room_key, event_id, event.as_deref(), epoch),
        }
    }

    fn finish_redaction_page(&mut self, room: RoomKey, events: Option<Vec<EventDto>>, epoch: u64) {
        if self.redaction_epoch(&room) != epoch {
            return;
        }
        let again = {
            let Some(state) = self.stale_redactions.get_mut(&room) else {
                return;
            };
            let again = state.again;
            state.inflight = false;
            state.again = false;
            again
        };
        // Matching ids only. A history jump keeps every row the page does not
        // name, and a page event that was not loaded is not appended.
        if let Some(events) = events.as_ref() {
            self.patch_room_from_server(&room, events);
            self.reread_changed_polls(&room, Instant::now());
            if let Some(state) = self.stale_redactions.get_mut(&room) {
                state.page_done = !again;
                state
                    .restore_events
                    .retain(|id| !events.iter().any(|event| &event.event_id == id));
            }
        }
        let more = self
            .stale_redactions
            .get(&room)
            .is_some_and(|state| !state.restore_events.is_empty());
        if again || (more && events.is_some()) {
            self.spawn_redaction_heal(&room);
            return;
        }
        if events.is_some() && !more {
            self.stale_redactions.remove(&room);
        }
    }

    fn finish_redaction_event(
        &mut self,
        room: RoomKey,
        event_id: String,
        event: Option<&EventDto>,
        epoch: u64,
    ) {
        if self.redaction_epoch(&room) != epoch || !self.stale_redactions.contains_key(&room) {
            return;
        }
        if let Some(event) = event {
            self.restore_event_from_server(&room, event);
            self.reread_changed_polls(&room, Instant::now());
        }
        let (again, more) = {
            let Some(state) = self.stale_redactions.get_mut(&room) else {
                return;
            };
            state.inflight = false;
            let again = state.again;
            state.again = false;
            if event.is_some() {
                state.restore_events.retain(|id| id != &event_id);
            }
            (again, !state.restore_events.is_empty())
        };
        if again || (more && event.is_some()) {
            self.spawn_redaction_heal(&room);
            return;
        }
        if event.is_some() && !more {
            self.stale_redactions.remove(&room);
        }
    }

    /// Copy one server snapshot onto loaded copies of the same ids.
    ///
    /// A timeline page is newest-first and may still carry `m.replace` rows.
    /// Fold those the way [`super::rooms::apply_edits`] does on load, oldest
    /// first, so a message that already shows its latest edit is not replaced
    /// by the original body. A redacted server row masks. An unredacted row
    /// copies body, content, and the reaction aggregate, which is how a folded
    /// `m.replace` — the edit row was never stored, and the original is showing
    /// the edited text — gets its previous body back when that edit is gone.
    /// Rows the page does not mention stay as they are. A local mask is not
    /// cleared by an unredacted snapshot.
    fn patch_room_from_server(&mut self, room: &RoomKey, events: &[EventDto]) {
        let mut events = events.to_vec();
        events.sort_by(|left, right| {
            left.origin_ts
                .cmp(&right.origin_ts)
                .then(left.arrival_order.cmp(&right.arrival_order))
        });
        super::rooms::apply_edits(&mut events);
        for event in &events {
            if event.redacted {
                let id = event.redaction_event_id.clone().unwrap_or_default();
                self.mask_redacted_message(room, &event.event_id, &id);
            } else {
                self.restore_event_from_server(room, event);
            }
        }
    }

    /// Replace a loaded original with the server row after its edit was redacted.
    ///
    /// A local mask is left in place. The server row is the previous body only
    /// when the redaction has already landed; until then the stale mark stays.
    fn restore_event_from_server(&mut self, room: &RoomKey, server: &EventDto) {
        if server.redacted {
            let id = server.redaction_event_id.clone().unwrap_or_default();
            self.mask_redacted_message(room, &server.event_id, &id);
            return;
        }
        let body = server.body.clone();
        let content = server.content.clone();
        let reactions = server.reactions.clone();
        self.with_loaded_copies(room, &server.event_id, |event| {
            if event.redacted {
                return;
            }
            event.body = body.clone();
            event.content = content.clone();
            if server.poll.is_some() {
                event.poll.clone_from(&server.poll);
            }
            adopt_server_reactions(&mut event.reactions, &reactions);
        });
    }

    pub(super) fn with_loaded_copies(
        &mut self,
        room: &RoomKey,
        event_id: &str,
        mut apply: impl FnMut(&mut EventDto),
    ) {
        if let Some(events) = self.messages.events.get_mut(room) {
            if let Some(event) = events.iter_mut().find(|event| event.event_id == event_id) {
                apply(event);
            }
        }
        if let Some(cached) = self
            .reply_targets
            .get_mut(&(room.account_id, event_id.to_owned()))
        {
            apply(cached);
        }
        if let Some(search) = self.search_results.as_mut() {
            for result in &mut search.results {
                let event = &mut result.event;
                if event.account_id == room.account_id && event.event_id == event_id {
                    apply(event);
                }
            }
            for context in search.context_cache.values_mut() {
                for event in &mut context.events {
                    if event.account_id == room.account_id && event.event_id == event_id {
                        apply(event);
                    }
                }
            }
        }
    }

    pub(super) fn clear_stale_redaction(&mut self, room: &RoomKey) {
        self.stale_redactions.remove(room);
        let epoch = self.redaction_epochs.entry(room.clone()).or_default();
        *epoch = epoch.saturating_add(1);
    }

    pub(crate) fn is_own_event(&self, event: &EventDto) -> bool {
        self.live.own_senders.get(&event.account_id) == Some(&event.sender)
    }

    pub(crate) fn thread_event_counts_as_unread(
        &self,
        event: &EventDto,
        open_thread_root: Option<&str>,
    ) -> bool {
        event.counts_as_unread()
            && should_show_event(event, &self.display)
            && open_thread_root != event.thread_relation()
            && !self.is_own_event(event)
    }

    pub(crate) fn mark_thread_unread_from_event(
        &mut self,
        key: &RoomKey,
        root: &str,
        event: &EventDto,
    ) {
        let sender = self.sender_label(event);
        let body = event.display_body();
        let entry = self
            .unread_threads
            .entry(key.clone())
            .or_default()
            .entry(root.to_owned())
            .or_insert_with(|| UnreadThread {
                root_event_id: root.to_owned(),
                unread_count: 0,
                latest_event_id: event.event_id.clone(),
                latest_sender: sender.clone(),
                latest_body: body.clone(),
                latest_ts: event.origin_ts,
                recent: Vec::new(),
                counted: std::collections::HashSet::new(),
            });
        // A reply can be observed twice — live, then again by a timeline load
        // while it is still past the read marker. Count each id once.
        if !entry.counted.insert(event.event_id.clone()) {
            return;
        }
        entry.unread_count = entry.unread_count.saturating_add(1);
        if event.origin_ts >= entry.latest_ts {
            entry.latest_event_id = event.event_id.clone();
            entry.latest_sender = sender.clone();
            entry.latest_body = body.clone();
            entry.latest_ts = event.origin_ts;
        }
        entry
            .recent
            .retain(|preview| preview.event_id != event.event_id);
        entry.recent.push(UnreadThreadPreview {
            event_id: event.event_id.clone(),
            sender,
            body,
            origin_ts: event.origin_ts,
        });
        entry.recent.sort_by(|a, b| {
            b.origin_ts
                .cmp(&a.origin_ts)
                .then_with(|| b.event_id.cmp(&a.event_id))
        });
        entry.recent.truncate(UNREAD_THREAD_PREVIEW_LIMIT);
    }

    pub(crate) fn rebuild_display_names(&mut self, room: &RoomDto, events: &[EventDto]) {
        let key = RoomKey::from(room);
        self.rooms.display_names.remove(&key);
        for event in events {
            self.remember_display_name_from_event(&key, event);
        }
    }

    /// Add display names from an incrementally loaded history slice without
    /// clearing or overriding names already known for the room. Full timeline
    /// loads rebuild from their complete snapshot and then seed current `/members`
    /// state; PageUp/PageDown loads only a partial slice, so replacing the map
    /// here would make existing senders fall back to raw MXIDs.
    pub(crate) fn merge_missing_display_names_from_events(
        &mut self,
        room: &RoomDto,
        events: &[EventDto],
    ) {
        let key = RoomKey::from(room);
        let map = self.rooms.display_names.entry(key).or_default();
        for event in events {
            if event.event_type != "m.room.member" {
                continue;
            }
            let user_id = event.state_key().unwrap_or(&event.sender);
            let Some(display_name) = event.membership_display_name() else {
                continue;
            };
            map.entry(user_id.to_owned())
                .or_insert_with(|| display_name.to_owned());
        }
    }

    /// Merge member-state display names into the map for `room`. Called after
    /// `rebuild_display_names` so the authoritative current state overwrites any
    /// stale name from an older membership event in the timeline page. Members
    /// with no `display_name` (or an empty one) are left as-is; we never blank
    /// out a name we already derived from the timeline.
    pub(crate) fn seed_display_names_from_members(
        &mut self,
        room: &RoomDto,
        members: &[MemberDto],
    ) {
        self.seed_display_names_for_key(RoomKey::from(room), members);
    }

    fn seed_display_names_for_key(&mut self, key: RoomKey, members: &[MemberDto]) {
        let map = self.rooms.display_names.entry(key).or_default();
        for member in members {
            if let Some(name) = member
                .display_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
            {
                map.insert(member.user_id.clone(), name.to_owned());
            }
        }
    }

    /// True when a non-empty display name is already known for `sender` in `key`'s
    /// room. Used to decide whether a live message warrants a `/members` refresh.
    fn display_name_known(&self, key: &RoomKey, sender: &str) -> bool {
        self.rooms
            .display_names
            .get(key)
            .and_then(|names| names.get(sender))
            .is_some_and(|name| !name.trim().is_empty())
    }

    /// Fetch `/members` in the background to resolve sender display names for a
    /// room the user is actively watching, triggered when a live message arrives
    /// from a sender we have no name for (e.g. someone who joined after the last
    /// full load). Rate-limited per room by [`MEMBERS_REFRESH_COOLDOWN`] so a
    /// burst of messages from unknown senders triggers at most one fetch per
    /// window; returns immediately and never blocks the event loop.
    pub(crate) fn spawn_members_refresh(&mut self, key: RoomKey) {
        let Some(tx) = self.members_tx.clone() else {
            return;
        };
        let now = Instant::now();
        if self
            .members_refresh_after
            .get(&key)
            .is_some_and(|after| now < *after)
        {
            return;
        }
        self.members_refresh_after
            .insert(key.clone(), now + MEMBERS_REFRESH_COOLDOWN);
        let client = self.client.clone();
        let account_id = key.account_id;
        let room_id = key.room_id.clone();
        let workers = self.members_workers.clone();
        tokio::spawn(async move {
            // Bound sender-roster work during bursts of unknown senders.
            let Ok(_permit) = workers.acquire().await else {
                return;
            };
            let members = client.room_members(account_id, &room_id).await.ok();
            let _ = tx.send(MembersOutcome {
                room_key: key,
                members,
            });
        });
    }

    /// Apply a completed [`MembersOutcome`] by overlaying its display names onto
    /// the room map. Room-keyed, so a result that lands after the user navigates
    /// away updates that room's names harmlessly and shows when they return.
    pub(crate) fn apply_members_outcome(&mut self, outcome: MembersOutcome) {
        let MembersOutcome { room_key, members } = outcome;
        // A failed read says nothing about the room, so it must not be recorded
        // as "has no derivable title" — the cooldown allows a retry instead.
        let Some(members) = members else {
            return;
        };
        self.seed_display_names_for_key(room_key, &members);
    }

    fn remember_display_name_from_event(&mut self, key: &RoomKey, event: &EventDto) {
        if event.event_type != "m.room.member" {
            return;
        }
        let user_id = event.state_key().unwrap_or(&event.sender);
        let Some(display_name) = event.membership_display_name() else {
            return;
        };
        self.rooms
            .display_names
            .entry(key.clone())
            .or_default()
            .insert(user_id.to_owned(), display_name.to_owned());
    }

    pub(crate) fn sender_label(&self, event: &EventDto) -> String {
        let key = RoomKey {
            account_id: event.account_id,
            room_id: event.room_id.clone(),
        };
        let display_name = self
            .rooms
            .display_names
            .get(&key)
            .and_then(|names| names.get(&event.sender))
            .filter(|name| !name.trim().is_empty())
            .cloned();
        if let Some(name) = display_name {
            return name;
        }
        // No displayname is known for this sender. Dense mode shortens the mxid
        // to its bare `@localpart` (dropping the homeserver); normal mode shows
        // the full `@user:homeserver`.
        match self.display.message_density {
            MessageDensity::Dense => super::account_localpart(&event.sender)
                .map(|local| format!("@{local}"))
                .unwrap_or_else(|| event.sender.clone()),
            MessageDensity::Normal => event.sender.clone(),
        }
    }

    pub(crate) fn selected_room(&self) -> Option<&RoomDto> {
        self.rooms
            .selected
            .and_then(|index| self.rooms.rooms.get(index))
    }

    pub(crate) fn selected_raw_events(&self) -> &[EventDto] {
        self.selected_room()
            .and_then(|room| self.messages.events.get(&RoomKey::from(room)))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(crate) fn selected_reactions(&self) -> HashMap<String, Vec<(String, usize)>> {
        collect_reactions(self.selected_raw_events())
    }

    pub(crate) fn selected_events(&self) -> Vec<&EventDto> {
        let thread_panel = self.thread_panel.as_deref();
        self.selected_room()
            .and_then(|room| self.messages.events.get(&RoomKey::from(room)))
            .map(|events| {
                events
                    .iter()
                    .filter(|event| should_show_event(event, &self.display))
                    .filter(|event| {
                        thread_visible(event, thread_panel, &self.promoted_thread_events)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn selected_message_id(&self) -> Option<&str> {
        self.messages.selection.as_deref()
    }

    fn selection_status(&self, index: usize, count: usize) -> String {
        let mut s = format!("selected message {} of {}", index + 1, count);
        if self
            .selected_message_event()
            .and_then(|e| e.image_mxc())
            .is_some()
        {
            s.push_str(&format!(
                "  [{}: preview image]",
                self.shortcuts.media_preview.label()
            ));
        }
        if let Some(action) = self.selected_poll_hint() {
            s.push_str(&format!(
                "  [{}: {action}]",
                self.shortcuts.open_poll.label()
            ));
        }
        // Hint the thread-open shortcut when the selected message heads a thread
        // and we are not already inside the panel (ADR 0032 M2).
        if self.thread_panel.is_none()
            && self
                .selected_message_event()
                .is_some_and(|event| self.is_thread_root(&event.event_id))
        {
            s.push_str(&format!(
                "  [{}: open thread]",
                self.shortcuts.thread.label()
            ));
        }
        s
    }

    pub(crate) fn selected_message_event(&self) -> Option<&EventDto> {
        let selected_message = self.messages.selection.as_deref()?;
        self.selected_events()
            .into_iter()
            .find(|event| event.event_id == selected_message)
    }

    pub(crate) fn move_selected_message(&mut self, offset: isize) {
        let Some((event_id, next, event_count)) = ({
            let events = self.selected_events();
            if events.is_empty() {
                None
            } else {
                let next = selected_message_target_index(
                    events.as_slice(),
                    self.messages.selection.as_deref(),
                    offset,
                );
                Some((events[next].event_id.clone(), next, events.len()))
            }
        }) else {
            self.messages.selection = None;
            self.status = Status::from("no displayed messages".to_owned());
            return;
        };
        self.messages.selection = Some(event_id);
        self.ensure_message_index_visible(next);
        self.status = Status::from(self.selection_status(next, event_count));
    }

    pub(crate) fn jump_to_first_message(&mut self) {
        let events = self.selected_events();
        if events.is_empty() {
            self.messages.selection = None;
            self.status = Status::from("no displayed messages".to_owned());
            return;
        }
        let count = events.len();
        let event_id = events[0].event_id.clone();
        self.messages.selection = Some(event_id);
        self.ensure_message_index_visible(0);
        self.status = Status::from(format!("selected message 1 of {}", count));
    }

    pub(crate) fn jump_to_last_message(&mut self) {
        self.last_jump_ts = None;
        let events = self.selected_events();
        if events.is_empty() {
            self.messages.selection = None;
            self.status = Status::from("no displayed messages".to_owned());
            return;
        }
        let count = events.len();
        let last = count - 1;
        let event_id = events[last].event_id.clone();
        self.messages.selection = Some(event_id);
        self.ensure_message_index_visible(last);
        self.status = Status::from(format!("selected message {} of {}", count, count));
    }

    pub(crate) fn page_selected_message(&mut self, direction: isize) {
        self.ensure_message_layout();
        let page = self.messages.page_size.max(1);
        let Some((event_id, next, event_count)) = ({
            let events = self.selected_events();
            if events.is_empty() {
                None
            } else {
                let ranges = self.cached_message_ranges();
                let total_lines = ranges
                    .last()
                    .map(|range| range.end)
                    .unwrap_or_default()
                    .max(1);
                let current_index = self
                    .messages
                    .selection
                    .as_deref()
                    .and_then(|event_id| events.iter().position(|event| event.event_id == event_id))
                    .unwrap_or_else(|| {
                        if direction.is_negative() {
                            message_index_at_line(
                                ranges,
                                self.messages.scroll.saturating_add(page.saturating_sub(1)),
                            )
                        } else {
                            message_index_at_line(ranges, self.messages.scroll)
                        }
                    });
                let current_line = ranges
                    .get(current_index)
                    .map(|range| range.start)
                    .unwrap_or_default();
                let target_line = if direction.is_negative() {
                    current_line.saturating_sub(page)
                } else {
                    current_line
                        .saturating_add(page)
                        .min(total_lines.saturating_sub(1))
                };
                let next = message_index_at_line(ranges, target_line);
                Some((events[next].event_id.clone(), next, events.len()))
            }
        }) else {
            self.messages.selection = None;
            self.status = Status::from("no displayed messages".to_owned());
            return;
        };
        self.messages.selection = Some(event_id);
        self.ensure_message_index_visible(next);
        self.status = Status::from(self.selection_status(next, event_count));
    }

    pub(crate) fn ensure_message_index_visible(&mut self, index: usize) {
        self.ensure_message_layout();
        let ranges = self.cached_message_ranges();
        let Some(range) = ranges.get(index) else {
            return;
        };
        let page_size = self.messages.page_size.max(1);
        let total_lines = ranges.last().map(|range| range.end).unwrap_or_default();
        let max_scroll = total_lines.saturating_sub(page_size);
        let mut scroll = self.messages.scroll.min(max_scroll);
        if range.start < scroll || range.end > scroll.saturating_add(page_size) {
            scroll = range.start;
        }
        self.messages.scroll = scroll.min(max_scroll);
    }

    /// Select the closest loaded message at or after `pivot` (Unix ms) and center
    /// it in the pane, so a jump lands with later messages filling the lower
    /// half. Falls back to the newest loaded message when none is at or after
    /// `pivot` (e.g. the pivot lies past all loaded history).
    pub(crate) fn center_on_pivot(&mut self, pivot: i64) {
        let target = {
            let events = self.selected_events();
            events
                .iter()
                .enumerate()
                .filter(|(_, event)| event.origin_ts >= pivot)
                .min_by_key(|(_, event)| event.origin_ts)
                .or_else(|| {
                    events
                        .iter()
                        .enumerate()
                        .max_by_key(|(_, event)| event.origin_ts)
                })
                .map(|(index, event)| (index, event.event_id.clone()))
        };
        if let Some((index, event_id)) = target {
            self.messages.selection = Some(event_id);
            self.center_message_index(index);
        }
    }

    /// Scroll so the message at `index` sits roughly in the vertical middle of
    /// the pane, keeping earlier and later messages visible above and below it.
    /// Used by the day-skip shortcuts to frame the day they land on.
    pub(crate) fn center_message_index(&mut self, index: usize) {
        self.ensure_message_layout();
        let ranges = self.cached_message_ranges();
        let Some(range) = ranges.get(index) else {
            return;
        };
        let page_size = self.messages.page_size.max(1);
        let total_lines = ranges.last().map(|range| range.end).unwrap_or_default();
        let max_scroll = total_lines.saturating_sub(page_size);
        let scroll = range.start.saturating_sub(page_size / 2);
        self.messages.scroll = scroll.min(max_scroll);
    }

    pub(crate) async fn commit_room_search(&mut self, query: String) {
        if query.is_empty() {
            return;
        }
        let query_lower = query.to_ascii_lowercase();
        let all_matches: Vec<usize> = self
            .eligible_room_indices(self.active_account_filter())
            .into_iter()
            .filter(|&i| room_matches_search(&self.rooms.rooms[i], &query_lower))
            .collect();
        let found = all_matches.first().copied();
        self.last_search = Some(query);
        match found {
            Some(index) => {
                self.select_room_index(index).await;
                self.status = match_status(1, all_matches.len());
            }
            None => self.status = Status::Info("no match".to_owned()),
        }
    }

    pub(crate) async fn search_adjacent_room(&mut self, query: &str, forward: bool) {
        let query = query.to_ascii_lowercase();
        let all_matches: Vec<usize> = self
            .eligible_room_indices(self.active_account_filter())
            .into_iter()
            .filter(|&i| room_matches_search(&self.rooms.rooms[i], &query))
            .collect();
        if all_matches.is_empty() {
            self.status = Status::Info("no more matches".to_owned());
            return;
        }
        let found = next_match_index(
            &all_matches,
            self.rooms.selected,
            forward,
            self.display.search_wrap,
        );
        match found {
            Some(index) => {
                self.select_room_index(index).await;
                let match_num = all_matches.iter().position(|&i| i == index).unwrap_or(0) + 1;
                self.status = match_status(match_num, all_matches.len());
            }
            None => self.status = Status::Info("no more matches".to_owned()),
        }
    }

    pub(crate) fn commit_message_search(&mut self, query: String) {
        if query.is_empty() {
            return;
        }
        let query_lower = query.to_ascii_lowercase();
        let current_id = self.messages.selection.clone();
        let (found, total_matches) = {
            let events = self.selected_events();
            let all_matches: Vec<(usize, String)> = events
                .iter()
                .enumerate()
                .filter(|(_, event)| message_matches_search(event, &query_lower))
                .map(|(i, event)| (i, event.event_id.clone()))
                .collect();
            let total = all_matches.len();
            let cursor_pos = current_id
                .as_deref()
                .and_then(|id| events.iter().position(|e| e.event_id == id));
            let found = if let Some(pos) = cursor_pos {
                all_matches
                    .iter()
                    .find(|(i, _)| *i > pos)
                    .or_else(|| all_matches.first())
                    .cloned()
            } else {
                all_matches.first().cloned()
            };
            let match_num = found
                .as_ref()
                .and_then(|(i, _)| all_matches.iter().position(|(j, _)| j == i))
                .map(|p| p + 1)
                .unwrap_or(1);
            (found.map(|(i, id)| (i, id, match_num)), total)
        };
        self.last_search = Some(query);
        match found {
            Some((index, event_id, match_num)) => {
                self.messages.selection = Some(event_id);
                self.ensure_message_index_visible(index);
                self.status = match_status(match_num, total_matches);
            }
            None => self.status = Status::Info("no match".to_owned()),
        }
    }

    pub(crate) fn search_adjacent_message(&mut self, query: &str, forward: bool) {
        let query = query.to_ascii_lowercase();
        let current_id = self.messages.selection.clone();
        let (found, total_matches) = {
            let events = self.selected_events();
            let current_pos = current_id
                .as_deref()
                .and_then(|id| events.iter().position(|event| event.event_id == id));
            let all_matches: Vec<(usize, String)> = events
                .iter()
                .enumerate()
                .filter(|(_, event)| message_matches_search(event, &query))
                .map(|(i, event)| (i, event.event_id.clone()))
                .collect();
            let total = all_matches.len();
            let found = if forward {
                let start = current_pos.map(|i| i + 1).unwrap_or(0);
                let direct = all_matches.iter().find(|(i, _)| *i >= start).cloned();
                if direct.is_some() || !self.display.search_wrap {
                    direct
                } else {
                    all_matches.first().cloned()
                }
            } else {
                let end = current_pos.unwrap_or(events.len());
                let direct = all_matches.iter().rev().find(|(i, _)| *i < end).cloned();
                if direct.is_some() || !self.display.search_wrap {
                    direct
                } else {
                    all_matches.last().cloned()
                }
            };
            let match_num = found
                .as_ref()
                .and_then(|(i, _)| all_matches.iter().position(|(j, _)| j == i))
                .map(|p| p + 1);
            (found.map(|(i, id)| (i, id, match_num.unwrap_or(1))), total)
        };
        match found {
            Some((index, event_id, match_num)) => {
                self.messages.selection = Some(event_id);
                self.ensure_message_index_visible(index);
                self.status = match_status(match_num, total_matches);
            }
            None => self.status = Status::Info("no more matches".to_owned()),
        }
    }

    /// Whether the newest message is on screen, so that the view moves with
    /// what is added below. Never in a history jump.
    pub(super) fn follows_tail(&self) -> bool {
        let bottom = self
            .selected_display_line_count()
            .saturating_sub(self.messages.page_size);
        self.last_jump_ts.is_none()
            && (self.messages.scroll == usize::MAX || self.messages.scroll >= bottom)
    }

    /// Total rendered lines for the selected timeline, from the cached layout.
    ///
    /// Read directly rather than through `ensure_message_layout`: the
    /// callers measure the pane *before* a live change to it, so the layout
    /// from the last draw is precisely the state they want.
    fn selected_display_line_count(&self) -> usize {
        self.cached_message_ranges()
            .last()
            .map(|range| range.end)
            .unwrap_or_default()
    }

    /// Per-image body heights, from the decoded-image cache.
    ///
    /// Shared by the layout cache and by `draw`, which previously derived this
    /// separately with the same logic. Only entries that differ from
    /// `IMAGE_THUMB_ROWS` are stored, so the map stays small: an empty map means
    /// every image is at the default height, while a missing single entry would
    /// force that image back to the default and desync nav from what is drawn.
    pub(crate) fn image_thumb_rows(&self, events: &[&EventDto]) -> ImageThumbRows {
        let font_size = self.picker.font_size();
        events
            .iter()
            .filter_map(|event| {
                let (account_id, mxc_url) = event.image_mxc()?;
                let key = MediaKey::new(account_id, mxc_url.clone());
                let thumb_h = if let Some(ImageState::Ready(img)) = self.image_cache.get(&key) {
                    let nat = Resize::natural_size(img, font_size);
                    (nat.height as usize).clamp(1, IMAGE_THUMB_ROWS)
                } else {
                    IMAGE_THUMB_ROWS
                };
                (thumb_h != IMAGE_THUMB_ROWS).then_some(((account_id, mxc_url), thumb_h))
            })
            .collect()
    }

    pub(crate) fn sender_labels(&self, events: &[&EventDto]) -> Vec<String> {
        events
            .iter()
            .map(|event| self.sender_label(event))
            .collect()
    }
}

pub(crate) fn should_show_event(event: &EventDto, display: &DisplayOptions) -> bool {
    if event.event_type == "m.reaction" || event.is_poll_response() {
        return false;
    }
    // Whatever the display options say, an end shows only if it closed its
    // poll, and an edited poll shows on the poll's own row.
    if event.is_poll_end() {
        return event.closed_poll().is_some();
    }
    if event.is_poll_start() && event.replaced_event().is_some() {
        return false;
    }
    display.show_state_events || event.is_message_event() || event.is_membership_event()
}

pub(crate) fn room_matches_search(room: &RoomDto, query: &str) -> bool {
    [
        Some(room.room_id.as_str()),
        room.canonical_alias.as_deref(),
        room.name.as_deref(),
        room.display_name.as_deref(),
        room.topic.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|field| contains_ascii_case_insensitive(field, query))
}

/// `haystack.to_ascii_lowercase().contains(needle)` without the allocation.
///
/// `needle` is already lowercased by the caller. The room-name filter runs this
/// over every room on every keystroke *and* every frame; allocating a lowercased
/// copy of each room's id, alias, name, and topic there was four `String`s per
/// room per pass (#189). Byte windows are exact here because
/// `to_ascii_lowercase` only ever folded ASCII, which is what
/// `eq_ignore_ascii_case` compares.
pub(crate) fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let needle = needle.as_bytes();
    haystack.len() >= needle.len()
        && haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn message_matches_search(event: &EventDto, query: &str) -> bool {
    if event.redacted {
        return false;
    }
    // Both callers pass an already-lowercased query, so this is the same match
    // the `to_ascii_lowercase().contains(..)` form made — without allocating a
    // lowercased copy of every message body on each `/n`, `/N` and search
    // commit, which is the allocation `room_matches_search` above already
    // stopped making.
    event
        .body
        .as_deref()
        .is_some_and(|body| contains_ascii_case_insensitive(body, query))
}

#[cfg(test)]
mod tests {
    use super::contains_ascii_case_insensitive;

    /// The allocation-free matcher must agree with the
    /// `to_ascii_lowercase().contains(..)` it replaced, including on the
    /// non-ASCII input where `to_ascii_lowercase` deliberately does nothing.
    #[test]
    fn case_insensitive_contains_matches_the_allocating_form() {
        let cases = [
            ("Ops Room", "ops"),
            ("Ops Room", "ROOM"),
            ("Ops Room", "room"),
            ("Ops Room", "zzz"),
            ("", "x"),
            ("x", ""),
            ("short", "much longer needle"),
            ("!AbC:example.com", "abc:example"),
            // `to_ascii_lowercase` leaves these alone, so both forms agree that
            // an uppercase non-ASCII needle does not match its lowercase form.
            ("Ärger", "ärger"),
            ("Ärger", "Ärger"),
            ("straße", "STRASSE"),
        ];
        for (haystack, needle) in cases {
            assert_eq!(
                contains_ascii_case_insensitive(haystack, needle),
                haystack
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase()),
                "disagreed on {haystack:?} / {needle:?}"
            );
        }
    }
}
