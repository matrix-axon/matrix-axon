//! Polls (ADR 0155 step 5): reading them again when they change, voting,
//! ending and creating.
//!
//! The server counts the votes and says which end closed a poll. The TUI keeps
//! the answer on each start and end row (`EventDto::poll`) and never works
//! anything out from vote or end events itself. A timeline read brings the
//! poll with the row. A live frame does not, so a row that arrives live, and
//! any row named by a `poll.changed` frame, is filled in by a read from here.

mod form;
mod view;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::api::{
    ApiError, AxonClient, CapabilitiesDto, EventDto, NewPollRequest, PollDto, PowerLevelsDto,
};

use crate::keymap::plain_letter;

use super::read_markers::{ReadMarker, ReceiptTarget};
use super::{App, Mode, PopupKind, RoomKey, Status};

pub(super) use form::PollForm;
pub(crate) use view::poll_event_lines;

/// How long after one read of a poll the next may start, so a burst of votes
/// costs a couple of reads and not one each.
const READ_SPACING: Duration = Duration::from_millis(500);
/// The wait after a failed read, doubled for each failure in a row.
const READ_RETRY: Duration = Duration::from_secs(5);
const READ_RETRY_MAX: Duration = Duration::from_secs(60);
/// Reads running at once, for all polls together. A reconnect asks for every
/// poll on screen.
const READS_AT_ONCE: usize = 2;
/// The wait after `GET /v1/capabilities` failed.
const SUPPORT_RETRY: Duration = Duration::from_secs(30);

/// How long a change is remembered for a page that was asked for before it and
/// arrives after it. Longer than a page and what is read with it may take.
const CHANGE_MEMORY: Duration = Duration::from_secs(120);
/// Changes remembered at once. The oldest goes first.
const CHANGES_REMEMBERED: usize = 1000;

const UNSUPPORTED: &str = "this Axon server does not support polls";
const BUSY: &str = "a poll request is already in progress";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PollKey {
    pub(crate) room: RoomKey,
    /// The poll's start event.
    pub(crate) event_id: String,
}

/// One poll's reads. An entry lives until [`READ_SPACING`] after the last one.
struct PollRead {
    /// Something changed since the last read started.
    wanted: bool,
    in_flight: bool,
    not_before: Instant,
    failures: u32,
}

/// The open `/vote` popup.
struct PollPopup {
    key: PollKey,
    poll: PollDto,
    /// The highlighted answer's ID, not its position: an edit can reorder the
    /// answers while the popup is open.
    cursor: String,
    /// Answers marked and not sent yet, in a poll that allows several. `None`
    /// until one is changed, and the current vote is shown until then.
    marked: Option<Vec<String>>,
    /// Whether this account may end the poll.
    can_end: bool,
    /// The question whether to end the poll is on screen.
    confirming_end: bool,
    /// The keys went past the first or last answer and scrolled instead, so the
    /// highlighted answer is not brought back into view.
    scrolled: bool,
    from_message_list: bool,
}

impl PollPopup {
    fn is_open_poll(&self) -> bool {
        self.poll.closed_at.is_none()
    }

    fn takes_several(&self) -> bool {
        self.poll.max_selections > 1
    }

    /// The answers shown as chosen.
    fn chosen(&self) -> &[String] {
        self.marked.as_deref().unwrap_or(&self.poll.my_answers)
    }

    /// `false` when the cursor is at that end already.
    fn move_cursor(&mut self, offset: isize) -> bool {
        let position = self
            .poll
            .answers
            .iter()
            .position(|answer| answer.id == self.cursor)
            .unwrap_or(0);
        let last = self.poll.answers.len().saturating_sub(1);
        let next = position.saturating_add_signed(offset).min(last);
        if let Some(answer) = self.poll.answers.get(next) {
            self.cursor.clone_from(&answer.id);
        }
        next != position
    }

    /// Mark or unmark the highlighted answer. `false` when that would be one
    /// answer too many.
    fn toggle(&mut self) -> bool {
        let mut marked = self.chosen().to_vec();
        if let Some(position) = marked.iter().position(|id| *id == self.cursor) {
            marked.remove(position);
        } else if marked.len() as u64 >= self.poll.max_selections {
            return false;
        } else {
            marked.push(self.cursor.clone());
        }
        self.marked = Some(marked);
        true
    }

    /// Take a newer copy of the poll, whose answers may have been edited.
    fn update(&mut self, poll: PollDto) {
        let has = |id: &String| poll.answers.iter().any(|answer| answer.id == *id);
        if let Some(marked) = self.marked.as_mut() {
            marked.retain(has);
            marked.truncate(usize::try_from(poll.max_selections).unwrap_or(usize::MAX));
        }
        if !has(&self.cursor) {
            self.cursor = first_answer(&poll);
        }
        self.confirming_end &= poll.closed_at.is_none();
        self.poll = poll;
    }
}

fn first_answer(poll: &PollDto) -> String {
    poll.answers
        .first()
        .map(|answer| answer.id.clone())
        .unwrap_or_default()
}

/// Something `/poll` or `/vote` sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PollSend {
    Create {
        poll: NewPollRequest,
        txn_id: Uuid,
    },
    /// No answers withdraws the vote.
    Vote {
        poll_id: String,
        answer_ids: Vec<String>,
    },
    End {
        poll_id: String,
    },
}

/// The result of a request this module started.
#[derive(Debug)]
pub(crate) enum PollOutcome {
    Support(Result<CapabilitiesDto, ApiError>),
    Read {
        key: PollKey,
        result: Result<PollDto, ApiError>,
    },
    Power {
        key: PollKey,
        result: Result<PowerLevelsDto, ApiError>,
    },
    Sent {
        room: RoomKey,
        send: PollSend,
        result: Result<(), ApiError>,
    },
}

#[derive(Default)]
pub(crate) struct Polls {
    /// `None` until the main loop wires it, and in unit tests.
    pub(crate) tx: Option<mpsc::UnboundedSender<PollOutcome>>,
    /// Whether the server has the poll endpoints. `None` until it has said.
    pub(super) supported: Option<bool>,
    support_checked: bool,
    support_in_flight: bool,
    support_retry_at: Option<Instant>,
    reads: HashMap<PollKey, PollRead>,
    /// When each poll last changed, for [`App::reread_changed_polls`].
    changed: HashMap<PollKey, Instant>,
    popup: Option<PollPopup>,
    /// The `/poll` form. It outlives its popup, so that Escape, a room switch
    /// or a failed send does not lose what was typed.
    pub(super) form: Option<PollForm>,
    /// A vote, an end or a new poll is on its way. One at a time.
    sending: bool,
    /// A result waiting for a prompt to give the entry line back.
    held_status: Option<String>,
    /// Ends that arrived live and that no read has confirmed yet.
    unconfirmed_ends: HashSet<String>,
}

#[cfg(test)]
impl Polls {
    pub(super) fn changes_remembered(&self) -> usize {
        self.changed.len()
    }
}

impl App {
    /// Main-loop tick: start the reads that are due.
    pub(crate) fn tick_polls(&mut self, now: Instant) {
        self.release_held_poll_status();
        self.read_poll_support(now);
        self.start_due_poll_reads(now);
        self.polls
            .changed
            .retain(|_, at| now.saturating_duration_since(*at) < CHANGE_MEMORY);
    }

    /// A `poll.changed` frame.
    pub(super) fn note_poll_changed(&mut self, key: PollKey, now: Instant) {
        let changed = &mut self.polls.changed;
        if changed.len() >= CHANGES_REMEMBERED && !changed.contains_key(&key) {
            let oldest = changed.iter().min_by_key(|(_, at)| **at);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                changed.remove(&oldest);
            }
        }
        changed.insert(key.clone(), now);
        self.request_poll_read(key, now);
    }

    /// A room's rows were replaced or patched from a read made in the
    /// background. It may have been answered before a change that has been
    /// announced since, so read the polls that changed lately.
    pub(super) fn reread_changed_polls(&mut self, room: &RoomKey, now: Instant) {
        let changed: Vec<PollKey> = self
            .polls
            .changed
            .keys()
            .filter(|key| key.room == *room)
            .cloned()
            .collect();
        for key in changed {
            self.request_poll_read(key, now);
        }
    }

    /// Frames were missed while the socket was down, and the server may have
    /// been upgraded: read every poll on screen again and ask what it supports.
    pub(crate) fn refresh_polls(&mut self, now: Instant) {
        self.polls.support_checked = false;
        self.polls.support_retry_at = None;
        let Some(room) = self.selected_room().map(RoomKey::from) else {
            return;
        };
        let held: HashSet<String> = self
            .selected_raw_events()
            .iter()
            .filter_map(EventDto::poll_id)
            .map(str::to_owned)
            .collect();
        for event_id in held {
            let room = room.clone();
            self.request_poll_read(PollKey { room, event_id }, now);
        }
    }

    fn read_poll_support(&mut self, now: Instant) {
        if self.polls.support_checked
            || self.polls.support_in_flight
            || self.polls.support_retry_at.is_some_and(|at| now < at)
        {
            return;
        }
        let Some(tx) = self.polls.tx.clone() else {
            return;
        };
        self.polls.support_in_flight = true;
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = tx.send(PollOutcome::Support(client.get_capabilities().await));
        });
    }

    fn apply_poll_support(&mut self, result: Result<CapabilitiesDto, ApiError>, now: Instant) {
        self.polls.support_in_flight = false;
        let supported = match result {
            Ok(capabilities) => capabilities.polls,
            Err(err) if err.is_missing_route() => false,
            // Keep an earlier answer, and ask again.
            Err(_) => {
                self.polls.support_retry_at = Some(now + SUPPORT_RETRY);
                return;
            }
        };
        self.polls.supported = Some(supported);
        self.polls.support_checked = true;
    }

    /// Whether to go on with `/poll` or `/vote`. Says why not.
    fn polls_offered(&mut self) -> bool {
        let refusal = match self.polls.supported {
            Some(true) => return true,
            Some(false) => UNSUPPORTED,
            None => "not known yet whether this Axon server supports polls; try again in a moment",
        };
        // Do not wait out the pause after a failure: someone is asking now.
        self.polls.support_retry_at = None;
        self.status = Status::from(refusal.to_owned());
        false
    }

    /// Read a poll again soon, if anything on screen shows it. Another room's
    /// rows are replaced by a new page when it is opened.
    pub(crate) fn request_poll_read(&mut self, key: PollKey, now: Instant) {
        if !self.holds_poll(&key) {
            return;
        }
        self.polls
            .reads
            .entry(key)
            .and_modify(|read| read.wanted = true)
            .or_insert(PollRead {
                wanted: true,
                in_flight: false,
                not_before: now,
                failures: 0,
            });
    }

    fn holds_poll(&self, key: &PollKey) -> bool {
        self.polls
            .popup
            .as_ref()
            .is_some_and(|popup| popup.key == *key)
            || (self
                .selected_room()
                .is_some_and(|room| RoomKey::from(room) == key.room)
                && self
                    .selected_raw_events()
                    .iter()
                    .any(|event| is_row_of(event, &key.event_id)))
    }

    fn start_due_poll_reads(&mut self, now: Instant) {
        let Some(tx) = self.polls.tx.clone() else {
            return;
        };
        let mut reads = std::mem::take(&mut self.polls.reads);
        reads.retain(|key, read| {
            read.in_flight
                || if read.wanted {
                    self.holds_poll(key)
                } else {
                    now < read.not_before
                }
        });
        let running = reads.values().filter(|read| read.in_flight).count();
        for (key, read) in reads
            .iter_mut()
            .filter(|(_, read)| read.wanted && !read.in_flight && now >= read.not_before)
            .take(READS_AT_ONCE.saturating_sub(running))
        {
            read.wanted = false;
            read.in_flight = true;
            read.not_before = now + READ_SPACING;
            let (client, tx, key) = (self.client.clone(), tx.clone(), key.clone());
            tokio::spawn(async move {
                let result = client.get_poll(key.room.account_id, &key.event_id).await;
                let _ = tx.send(PollOutcome::Read { key, result });
            });
        }
        self.polls.reads = reads;
    }

    pub(crate) fn apply_poll_outcome(&mut self, outcome: PollOutcome, now: Instant) {
        match outcome {
            PollOutcome::Support(result) => self.apply_poll_support(result, now),
            PollOutcome::Read { key, result } => self.apply_poll_read(&key, result, now),
            PollOutcome::Power { key, result } => {
                if let Some(popup) = self.polls.popup.as_mut().filter(|popup| popup.key == key) {
                    // Without an answer, ending the poll is not offered.
                    popup.can_end |= result.is_ok_and(|levels| levels.can_redact_others());
                }
            }
            PollOutcome::Sent { room, send, result } => {
                self.apply_poll_sent(room, send, result, now);
            }
        }
    }

    fn apply_poll_read(&mut self, key: &PollKey, result: Result<PollDto, ApiError>, now: Instant) {
        if let Some(read) = self.polls.reads.get_mut(key) {
            read.in_flight = false;
            match &result {
                Err(err) if err.is_transient() => {
                    let wait = READ_RETRY.saturating_mul(1 << read.failures.min(4));
                    read.failures = read.failures.saturating_add(1);
                    read.wanted = true;
                    read.not_before = now + wait.min(READ_RETRY_MAX);
                }
                _ => read.failures = 0,
            }
        }
        match result {
            // An answer about some other event would be drawn as this one's.
            Ok(poll) if poll.event_id == key.event_id => self.install_poll(key, Some(poll)),
            Err(err) if err.is_not_found() => self.install_poll(key, None),
            _ => {}
        }
    }

    /// Put a poll on every row that shows it. `None` when it is gone.
    fn install_poll(&mut self, key: &PollKey, poll: Option<PollDto>) {
        self.update_poll_popup(key, poll.as_ref());
        // A card that grows, or a closing row that appears, must not push the
        // newest message off the screen of someone who is reading there.
        let following = self.follows_tail();
        let mut rows = vec![key.event_id.clone()];
        if let Some(events) = self.messages.events.get(&key.room) {
            rows.extend(
                events
                    .iter()
                    .filter(|event| event.is_poll_end() && is_row_of(event, &key.event_id))
                    .map(|event| event.event_id.clone()),
            );
        }
        let poll = poll.map(Box::new);
        let mut changed = false;
        for row in &rows {
            self.with_loaded_copies(&key.room, row, |event| {
                if !event.redacted && event.poll != poll {
                    event.poll.clone_from(&poll);
                    changed = true;
                }
            });
        }
        for row in rows {
            self.confirm_live_end(&key.room, &row);
        }
        if changed && following {
            self.messages.scroll = usize::MAX;
        }
    }

    /// A closing row that arrived live stayed hidden until now. Do what
    /// `append_live_event` does for a row that shows at once: bring a reply in
    /// a closed thread into the main view, and count the row as read.
    fn confirm_live_end(&mut self, room: &RoomKey, event_id: &str) {
        if !self.polls.unconfirmed_ends.contains(event_id)
            || self.last_jump_ts.is_some()
            || self.selected_room().map(RoomKey::from).as_ref() != Some(room)
        {
            return;
        }
        let Some(event) = self
            .selected_raw_events()
            .iter()
            .find(|event| event.event_id == event_id && event.closed_poll().is_some())
        else {
            return;
        };
        let thread_root = event.thread_relation().map(str::to_owned);
        let marker = ReadMarker {
            event_id: event_id.to_owned(),
            origin_ts: event.origin_ts,
        };
        let receipt = ReceiptTarget {
            event_id: event_id.to_owned(),
            arrival_order: event.arrival_order,
        };
        self.polls.unconfirmed_ends.remove(event_id);
        if let Some(root) = thread_root.filter(|root| self.thread_panel.as_ref() != Some(root)) {
            self.promoted_thread_events.insert(event_id.to_owned());
            self.spawn_live_thread_root_fetch(room.account_id, room, &root);
        }
        self.note_room_read(room.clone(), marker, Some(receipt));
    }

    /// A poll row arrived live, so without its poll.
    pub(super) fn note_live_poll_row(&mut self, key: PollKey, end: Option<String>, now: Instant) {
        self.polls.unconfirmed_ends.extend(end);
        self.request_poll_read(key, now);
    }

    /// A page replaced the rows, and it says itself which ends count.
    pub(super) fn forget_unconfirmed_ends(&mut self) {
        self.polls.unconfirmed_ends.clear();
    }

    /// What the status line offers for a selected poll.
    pub(super) fn selected_poll_hint(&self) -> Option<&'static str> {
        let poll = shown_poll(self.selected_message_event()?)?;
        (self.polls.supported == Some(true)).then_some(if poll.closed_at.is_none() {
            "vote"
        } else {
            "poll results"
        })
    }

    /// `/vote`: open the selected poll, or the newest one on screen. A live
    /// message is selected by itself when nothing was, so a selection that is
    /// not a poll need not be the user's choice.
    pub(crate) fn open_poll_popup(&mut self) {
        let event = self
            .selected_message_event()
            .filter(|event| is_poll_row(event))
            .or_else(|| self.newest_poll_row())
            .cloned();
        self.open_poll_of(event);
    }

    /// The `open_poll` shortcut, which acts on the highlighted message only.
    pub(crate) fn open_selected_poll(&mut self) {
        let event = self
            .selected_message_event()
            .or_else(|| self.newest_poll_row())
            .filter(|event| !event.redacted)
            .cloned();
        self.open_poll_of(event);
    }

    fn newest_poll_row(&self) -> Option<&EventDto> {
        self.selected_events()
            .into_iter()
            .rev()
            .find(|event| is_poll_row(event))
    }

    fn open_poll_of(&mut self, event: Option<EventDto>) {
        if !self.polls_offered() {
            return;
        }
        let now = Instant::now();
        let (Some(event), Some(room)) = (event, self.selected_room().cloned()) else {
            self.status = Status::from("no poll on screen to vote in".to_owned());
            return;
        };
        let Some(poll) = shown_poll(&event).cloned() else {
            self.status = Status::from(if let Some(event_id) = event.poll_id() {
                let event_id = event_id.to_owned();
                let room = RoomKey::from(&room);
                self.request_poll_read(PollKey { room, event_id }, now);
                "this poll has not loaded yet; try again in a moment"
            } else {
                "the selected message is not a poll"
            });
            return;
        };
        let is_start = event.event_id == poll.event_id;
        let is_own = is_start && self.own_user_id_for(&room).as_ref() == Some(&event.sender);
        let key = PollKey {
            room: RoomKey::from(&room),
            event_id: poll.event_id.clone(),
        };
        let is_open = poll.closed_at.is_none();
        self.polls.popup = Some(PollPopup {
            key: key.clone(),
            cursor: poll
                .my_answers
                .first()
                .cloned()
                .unwrap_or_else(|| first_answer(&poll)),
            poll,
            marked: None,
            can_end: is_own,
            confirming_end: false,
            scrolled: false,
            from_message_list: self.mode == Mode::MessageList,
        });
        self.status = Status::Info(String::new());
        self.open_popup(PopupKind::Poll);
        // Who voted for what is only in this read, and the row may be stale.
        self.request_poll_read(key.clone(), now);
        if is_open && !is_own {
            self.read_poll_power(key);
        }
    }

    fn read_poll_power(&self, key: PollKey) {
        let Some(tx) = self.polls.tx.clone() else {
            return;
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            let result = client
                .room_power_levels(key.room.account_id, &key.room.room_id)
                .await;
            let _ = tx.send(PollOutcome::Power { key, result });
        });
    }

    fn update_poll_popup(&mut self, key: &PollKey, poll: Option<&PollDto>) {
        let Some(popup) = self.polls.popup.as_mut().filter(|popup| popup.key == *key) else {
            return;
        };
        match poll {
            Some(poll) => popup.update(poll.clone()),
            None => {
                self.close_poll_popup();
                self.status = Status::from("this poll is no longer available".to_owned());
            }
        }
    }

    fn close_poll_popup(&mut self) {
        let Some(popup) = self.polls.popup.take() else {
            return;
        };
        if self.mode == Mode::Popup(PopupKind::Poll) {
            self.mode = if popup.from_message_list {
                Mode::MessageList
            } else {
                Mode::Compose
            };
        }
        self.popup_scroll = 0;
    }

    /// Some other key or outcome changed the mode under the popup.
    pub(crate) fn discard_poll_popup_if_closed(&mut self) {
        if self.mode != Mode::Popup(PopupKind::Poll) {
            self.polls.popup = None;
        }
    }

    pub(crate) fn handle_poll_popup_key(&mut self, key: KeyEvent) {
        let leave = self.shortcuts.clear_input.matches(key);
        let submit = self.shortcuts.submit.matches(key);
        let page_up = key.code == KeyCode::PageUp || self.shortcuts.message_page_up.matches(key);
        let page_down =
            key.code == KeyCode::PageDown || self.shortcuts.message_page_down.matches(key);
        let Some(popup) = self.polls.popup.as_mut() else {
            self.mode = Mode::Compose;
            return;
        };
        if popup.confirming_end {
            // Only an explicit "y" ends the poll, as for a logout.
            if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                self.send_poll_end();
            } else if leave || matches!(key.code, KeyCode::Char('n' | 'N')) {
                popup.confirming_end = false;
            }
            return;
        }
        if leave {
            self.status = Status::Info(String::new());
            self.close_poll_popup();
            return;
        }
        let offset = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            _ if page_up => -8,
            _ if page_down => 8,
            _ => 0,
        };
        if !popup.is_open_poll() {
            // Nothing to choose, so the keys scroll.
            self.popup_scroll = self.popup_scroll.saturating_add_signed(offset);
            return;
        }
        // What is above the first answer or below the last can be taller than the
        // popup, so there the keys scroll.
        popup.scrolled = offset != 0 && !popup.move_cursor(offset);
        if popup.scrolled {
            self.popup_scroll = self.popup_scroll.saturating_add_signed(offset);
        }
        if offset != 0 {
            return;
        }
        if submit {
            self.send_poll_vote();
        } else if plain_letter(key, 'w') {
            self.withdraw_poll_vote();
        } else if plain_letter(key, 'e') {
            if popup.can_end {
                popup.confirming_end = true;
            } else {
                self.status = Status::from(
                    "only the person who started a poll, or a moderator, can end it".to_owned(),
                );
            }
        } else if key.code == KeyCode::Char(' ') {
            let max = popup.poll.max_selections;
            self.status = if !popup.takes_several() {
                let submit = self.shortcuts.submit.label();
                Status::from(format!("{submit} votes for the highlighted answer"))
            } else if popup.toggle() {
                Status::Info(String::new())
            } else {
                Status::from(format!("choose up to {max} answers"))
            };
        }
    }

    fn send_poll_vote(&mut self) {
        let Some(popup) = self.polls.popup.as_ref() else {
            return;
        };
        // With one answer to give there is nothing to mark first.
        let answer_ids = if popup.takes_several() {
            popup.chosen().to_vec()
        } else {
            vec![popup.cursor.clone()]
        };
        if answer_ids.is_empty() && popup.poll.my_answers.is_empty() {
            self.status = Status::from("choose an answer first".to_owned());
            return;
        }
        self.send_from_poll_popup(|poll_id| PollSend::Vote {
            poll_id,
            answer_ids,
        });
    }

    fn withdraw_poll_vote(&mut self) {
        if self
            .polls
            .popup
            .as_ref()
            .is_some_and(|popup| popup.poll.my_answers.is_empty())
        {
            self.status = Status::from("you have no vote to withdraw".to_owned());
            return;
        }
        self.send_from_poll_popup(|poll_id| PollSend::Vote {
            poll_id,
            answer_ids: Vec::new(),
        });
    }

    fn send_poll_end(&mut self) {
        self.send_from_poll_popup(|poll_id| PollSend::End { poll_id });
    }

    fn send_from_poll_popup(&mut self, send: impl FnOnce(String) -> PollSend) {
        let Some(key) = self.polls.popup.as_ref().map(|popup| popup.key.clone()) else {
            return;
        };
        if self.send_poll_request(key.room, send(key.event_id)) {
            self.close_poll_popup();
        }
    }

    /// Start a request, or say that one is running already.
    fn send_poll_request(&mut self, room: RoomKey, send: PollSend) -> bool {
        if self.polls.sending {
            self.status = Status::from(BUSY.to_owned());
            return false;
        }
        let Some(tx) = self.polls.tx.clone() else {
            return false;
        };
        self.polls.sending = true;
        self.status = Status::from(
            match &send {
                PollSend::Create { .. } => "sending the poll…",
                PollSend::Vote { answer_ids, .. } if answer_ids.is_empty() => {
                    "withdrawing your vote…"
                }
                PollSend::Vote { .. } => "sending your vote…",
                PollSend::End { .. } => "ending the poll…",
            }
            .to_owned(),
        );
        let client = self.client.clone();
        tokio::spawn(async move {
            let (request_room, request) = (room.clone(), send.clone());
            // Deliver an outcome even if the request task exits unexpectedly.
            let result =
                tokio::spawn(async move { deliver(&client, &request_room, &request).await })
                    .await
                    .unwrap_or_else(|_| {
                        Err(ApiError::Request("poll request task stopped".to_owned()))
                    });
            let _ = tx.send(PollOutcome::Sent { room, send, result });
        });
        true
    }

    fn apply_poll_sent(
        &mut self,
        room: RoomKey,
        send: PollSend,
        result: Result<(), ApiError>,
        now: Instant,
    ) {
        self.polls.sending = false;
        self.polls.held_status = Some(sent_message(&send, &result));
        self.release_held_poll_status();
        match send {
            PollSend::Create { txn_id, .. } => self.settle_poll_form(txn_id, &result),
            // Whatever came of it, the poll on screen may be out of date: a
            // failure can mean that it has closed, or that the vote landed.
            PollSend::Vote { poll_id, .. } | PollSend::End { poll_id } => {
                let event_id = poll_id;
                self.request_poll_read(PollKey { room, event_id }, now);
            }
        }
    }

    /// Show what came of a request once no prompt owns the entry line. The
    /// vote popup does not: its own question is in its body.
    fn release_held_poll_status(&mut self) {
        if self.prompt_owns_entry_line() && self.mode != Mode::Popup(PopupKind::Poll) {
            return;
        }
        let Some(message) = self.polls.held_status.take() else {
            return;
        };
        if self.mode == Mode::Compose && self.input.buffer.is_empty() {
            self.pending_command_response = Some(message.clone());
        }
        self.status = Status::from(message);
    }
}

/// Whether `event` opened or closed a poll, loaded or not.
fn is_poll_row(event: &EventDto) -> bool {
    !event.redacted && (event.poll_id().is_some() || event.started_poll().is_some())
}

/// Whether `event` is the start of the poll `poll_id`, or says it ends it.
fn is_row_of(event: &EventDto, poll_id: &str) -> bool {
    event.event_id == poll_id || event.poll_id() == Some(poll_id)
}

/// The poll a row shows, whether it opened or closed it.
fn shown_poll(event: &EventDto) -> Option<&PollDto> {
    event.started_poll().or_else(|| event.closed_poll())
}

async fn deliver(client: &AxonClient, room: &RoomKey, send: &PollSend) -> Result<(), ApiError> {
    let (account_id, room_id) = (room.account_id, room.room_id.as_str());
    match send {
        PollSend::Create { poll, txn_id } => {
            client
                .create_poll(account_id, room_id, poll, *txn_id)
                .await?
        }
        PollSend::Vote {
            poll_id,
            answer_ids,
        } => {
            client
                .vote_in_poll(account_id, room_id, poll_id, answer_ids)
                .await?
        }
        PollSend::End { poll_id } => client.end_poll(account_id, room_id, poll_id).await?,
    };
    Ok(())
}

/// The server sent the event on and cannot say whether it arrived.
fn is_unconfirmed(err: &ApiError) -> bool {
    err.has_code("send_outcome_unconfirmed")
}

/// The request got no usable answer, or failed further on, which does not mean
/// that nothing was sent.
fn is_unanswered(err: &ApiError) -> bool {
    matches!(err, ApiError::Request(_) | ApiError::Json(_))
        || matches!(err, ApiError::Status { status, .. } if status.is_server_error())
}

/// Whether what was sent can be in the room in spite of `err`.
fn may_have_arrived(err: &ApiError) -> bool {
    is_unconfirmed(err) || is_unanswered(err)
}

fn sent_message(send: &PollSend, result: &Result<(), ApiError>) -> String {
    let Err(err) = result else {
        return match send {
            PollSend::Create { .. } => "poll sent",
            PollSend::Vote { answer_ids, .. } if answer_ids.is_empty() => "vote withdrawn",
            PollSend::Vote { .. } => "vote sent",
            PollSend::End { .. } => "poll ended",
        }
        .to_owned();
    };
    let closed = err.has_code("poll_closed");
    let unanswered = is_unanswered(err);
    match send {
        PollSend::Vote { .. } if closed => {
            "the poll has ended, so your vote was not sent".to_owned()
        }
        PollSend::End { .. } if closed => "the poll has already ended".to_owned(),
        PollSend::Create { .. } if is_unconfirmed(err) => {
            "Axon could not confirm that the poll was sent. Check the room first: /poll opens it \
             again, and sending it would post a second poll if the first one arrived"
                .to_owned()
        }
        PollSend::Create { .. } if unanswered => format!(
            "sending the poll failed: {err}; it may still arrive. /poll opens it again, and \
             sending it unchanged will not post it twice"
        ),
        PollSend::Create { .. } => {
            format!("the poll was not sent: {err}. /poll opens it again")
        }
        PollSend::Vote { .. } if unanswered => {
            format!("sending your vote failed: {err}; it may still count, and you can vote again")
        }
        PollSend::Vote { .. } => format!("your vote was not sent: {err}"),
        PollSend::End { .. } if unanswered => {
            format!("ending the poll failed: {err}; it may still end")
        }
        PollSend::End { .. } => format!("the poll was not ended: {err}"),
    }
}
