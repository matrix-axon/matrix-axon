//! The `/poll` form. A poll cannot be edited once it is sent, so Enter only
//! moves on until the last row, which is the one that sends.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use uuid::Uuid;

use crate::api::{ApiError, NewPollRequest, PollKind};
use crate::wrap::RichSpan;

use super::super::keywords::shown;
use super::super::{App, Mode, PopupKind, RoomKey, Status};
use super::view::{PopupBody, PopupContent};
use super::{is_unconfirmed, may_have_arrived, PollSend, BUSY};

/// The server's limits.
const MIN_ANSWERS: usize = 2;
const MAX_ANSWERS: usize = 20;
/// Per field. A whole poll has to fit in one Matrix event (64 KiB).
const MAX_FIELD_CHARS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Question,
    Answer(usize),
    Results,
    Choices,
    Send,
}

/// What a poll replies to, and the thread it goes in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Target {
    reply_to: Option<String>,
    thread_root: Option<String>,
}

/// A poll on its way, and what the form goes back to if it is refused.
#[derive(Debug)]
struct Sending {
    room: RoomKey,
    target: Target,
    poll: NewPollRequest,
    txn_id: Uuid,
    taken: Target,
}

#[derive(Debug)]
pub(in crate::app) struct PollForm {
    room: RoomKey,
    room_title: String,
    question: String,
    /// At least [`MIN_ANSWERS`], ending in a blank one while there is room for
    /// more.
    answers: Vec<String>,
    kind: PollKind,
    /// As chosen. The request holds it to the number of answers.
    max_selections: usize,
    field: Field,
    /// The `/reply` or `/thread` target that `/poll` took from the composer.
    /// It goes back there if the form closes without being sent, and stays
    /// here, for the next `/poll`, if the poll is refused.
    taken: Target,
    /// The thread that was open when the form was, used without a target.
    open_thread: Option<String>,
    /// Where the poll was sent when it may have arrived. The form keeps to that
    /// place: with another one, sending it again would post it twice.
    sent_to: Option<(RoomKey, Target)>,
    error: Option<String>,
    /// The last request that may have arrived and its ID, so that sending it
    /// unchanged cannot post the poll twice.
    attempt: Option<(RoomKey, NewPollRequest, Uuid)>,
    sending: Option<Sending>,
}

impl PollForm {
    fn new(room: RoomKey, question: String) -> Self {
        let field = if question.is_empty() {
            Field::Question
        } else {
            Field::Answer(0)
        };
        Self {
            room,
            room_title: String::new(),
            question,
            answers: vec![String::new(); MIN_ANSWERS],
            kind: PollKind::Disclosed,
            max_selections: 1,
            field,
            taken: Target::default(),
            open_thread: None,
            sent_to: None,
            error: None,
            attempt: None,
            sending: None,
        }
    }

    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![Field::Question];
        fields.extend((0..self.answers.len()).map(Field::Answer));
        fields.extend([Field::Results, Field::Choices, Field::Send]);
        fields
    }

    fn step(&mut self, offset: isize) {
        let fields = self.fields();
        let position = fields
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        let next = position
            .saturating_add_signed(offset)
            .min(fields.len().saturating_sub(1));
        self.field = fields[next];
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        match self.field {
            Field::Question => Some(&mut self.question),
            Field::Answer(index) => self.answers.get_mut(index),
            _ => None,
        }
    }

    /// Type or paste into the field in focus.
    fn insert(&mut self, text: &str) {
        self.error = None;
        let Some(buffer) = self.text_mut() else {
            return;
        };
        let room = MAX_FIELD_CHARS.saturating_sub(buffer.chars().count());
        let mut incoming = text
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch });
        buffer.extend(incoming.by_ref().take(room));
        if incoming.next().is_some() {
            self.error = Some(format!("a field holds up to {MAX_FIELD_CHARS} characters"));
        }
        self.offer_another_answer();
    }

    fn offer_another_answer(&mut self) {
        if self.answers.len() < MAX_ANSWERS
            && self
                .answers
                .last()
                .is_some_and(|last| !last.trim().is_empty())
        {
            self.answers.push(String::new());
        }
    }

    fn filled_answers(&self) -> Vec<String> {
        self.answers
            .iter()
            .map(|answer| answer.trim())
            .filter(|answer| !answer.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// The most answers a person may choose, as it would be sent.
    fn choices(&self) -> usize {
        self.max_selections
            .clamp(1, self.filled_answers().len().max(1))
    }

    /// Change the setting in focus.
    fn cycle(&mut self, forward: bool) {
        self.error = None;
        match self.field {
            Field::Results => {
                self.kind = match self.kind {
                    PollKind::Disclosed => PollKind::Undisclosed,
                    PollKind::Undisclosed => PollKind::Disclosed,
                };
            }
            Field::Choices => {
                let most = self.filled_answers().len().max(1);
                let choices = self.choices();
                self.max_selections = if forward {
                    (choices + 1).min(most)
                } else {
                    choices.saturating_sub(1).max(1)
                };
            }
            _ => {}
        }
    }

    /// The poll to send, or the field that stops it and why.
    fn request(&self) -> Result<NewPollRequest, (Field, String)> {
        let question = self.question.trim();
        if question.is_empty() {
            return Err((Field::Question, "the poll needs a question".to_owned()));
        }
        let answers = self.filled_answers();
        if answers.len() < MIN_ANSWERS {
            let blank = self
                .answers
                .iter()
                .position(|answer| answer.trim().is_empty())
                .unwrap_or(0);
            return Err((
                Field::Answer(blank),
                format!("the poll needs at least {MIN_ANSWERS} answers"),
            ));
        }
        let target = self.target();
        Ok(NewPollRequest {
            question: question.to_owned(),
            answers,
            kind: self.kind,
            max_selections: self.choices(),
            reply_to: target.reply_to,
            thread_root: target.thread_root,
        })
    }

    /// Where the poll goes: an explicit target, else where it was sent before,
    /// else the thread that is open.
    fn target(&self) -> Target {
        if self.taken != Target::default() {
            return Target {
                reply_to: self.taken.reply_to.clone(),
                thread_root: self
                    .taken
                    .thread_root
                    .clone()
                    .or_else(|| self.open_thread.clone()),
            };
        }
        match &self.sent_to {
            Some((room, target)) if *room == self.room => target.clone(),
            _ => Target {
                reply_to: None,
                thread_root: self.open_thread.clone(),
            },
        }
    }
}

impl App {
    /// `/poll [question]`. Without a question it opens the last form that was
    /// not sent, if there is one.
    pub(crate) fn open_poll_form(&mut self, question: Option<String>) {
        if !self.polls_offered() {
            return;
        }
        if self.polls.sending {
            self.status = Status::from(BUSY.to_owned());
            return;
        }
        let Some(room) = self.selected_room() else {
            self.status = Status::from("select a room before starting a poll".to_owned());
            return;
        };
        let key = RoomKey::from(room);
        let room_title = self.room_list_title(room);
        let taken = Target {
            reply_to: self.pending_reply.take(),
            thread_root: self.pending_thread.take(),
        };
        let mut form = match (question, self.polls.form.take()) {
            (None, Some(form)) => form,
            (question, _) => {
                let mut form = PollForm::new(key.clone(), String::new());
                if let Some(question) = question {
                    form.insert(&question);
                    form.field = Field::Answer(0);
                }
                form
            }
        };
        // A refused poll still has its own target, for the room it was meant for.
        if taken != Target::default() || form.room != key {
            form.taken = taken;
        }
        form.room = key;
        form.room_title = room_title;
        form.open_thread = self.thread_panel.clone();
        self.polls.form = Some(form);
        self.status = Status::Info(String::new());
        self.open_popup(PopupKind::PollForm);
    }

    pub(crate) fn handle_poll_form_key(&mut self, key: KeyEvent) {
        let leave = self.shortcuts.clear_input.matches(key);
        let submit = self.shortcuts.submit.matches(key);
        let next = self.shortcuts.complete.matches(key);
        let backspace = self.shortcuts.backspace.matches(key);
        let Some(form) = self.polls.form.as_mut() else {
            self.mode = Mode::Compose;
            return;
        };
        if leave {
            let returned = self.close_poll_form();
            self.status = Status::from(if returned {
                let cancel = self.shortcuts.clear_input.label();
                format!(
                    "poll not sent; /poll opens it again. Your next message still goes to the \
                     reply or thread you chose - {cancel} to cancel"
                )
            } else {
                "poll not sent; /poll opens it again".to_owned()
            });
        } else if submit {
            match form.field {
                Field::Send => self.submit_poll_form(),
                // A blank answer past the first two ends the list.
                Field::Answer(index)
                    if index >= MIN_ANSWERS
                        && form.answers.get(index).is_some_and(|a| a.trim().is_empty()) =>
                {
                    form.field = Field::Results;
                }
                _ => form.step(1),
            }
        } else if next || key.code == KeyCode::Down {
            form.step(1);
        } else if matches!(key.code, KeyCode::BackTab | KeyCode::Up) {
            form.step(-1);
        } else if backspace || key.code == KeyCode::Delete {
            form.error = None;
            if let Some(buffer) = form.text_mut() {
                buffer.pop();
            }
        } else if key.code == KeyCode::Char('u') && key.modifiers == KeyModifiers::CONTROL {
            form.error = None;
            if let Some(buffer) = form.text_mut() {
                buffer.clear();
            }
        } else if form.text_mut().is_none() {
            match key.code {
                KeyCode::Left => form.cycle(false),
                KeyCode::Right | KeyCode::Char(' ') => form.cycle(true),
                _ => {}
            }
        } else if let Some(ch) = crate::keymap::popup_filter_text_char(key) {
            form.insert(ch.encode_utf8(&mut [0; 4]));
        }
    }

    /// Close the form unsent. It keeps its text, and the target it took goes
    /// back to the composer unless the user has set another. `true` when one did.
    pub(crate) fn close_poll_form(&mut self) -> bool {
        self.mode = Mode::Compose;
        self.popup_scroll = 0;
        let room = self.selected_room().map(RoomKey::from);
        let Some(form) = self.polls.form.as_mut() else {
            return false;
        };
        let taken = std::mem::take(&mut form.taken);
        if taken == Target::default()
            || room.as_ref() != Some(&form.room)
            || self.pending_reply.is_some()
            || self.pending_thread.is_some()
        {
            return false;
        }
        self.pending_reply = taken.reply_to;
        self.pending_thread = taken.thread_root;
        true
    }

    /// A bracketed paste while the form is open. `false` when it is not.
    pub(crate) fn paste_into_poll_form(&mut self, text: &str) -> bool {
        if self.mode != Mode::Popup(PopupKind::PollForm) {
            return false;
        }
        if let Some(form) = self.polls.form.as_mut() {
            form.insert(text.trim());
        }
        true
    }

    fn submit_poll_form(&mut self) {
        let Some(form) = self.polls.form.as_mut() else {
            return;
        };
        let poll = match form.request() {
            Ok(poll) => poll,
            Err((field, error)) => {
                form.field = field;
                form.error = Some(error);
                return;
            }
        };
        let (room, target) = (form.room.clone(), form.target());
        let txn_id = match &form.attempt {
            Some((sent_to, sent, txn_id)) if *sent_to == room && *sent == poll => *txn_id,
            _ => Uuid::new_v4(),
        };
        let send = PollSend::Create {
            poll: poll.clone(),
            txn_id,
        };
        if !self.send_poll_request(room.clone(), send) {
            return;
        }
        if let Some(form) = self.polls.form.as_mut() {
            form.sending = Some(Sending {
                room,
                target,
                poll,
                txn_id,
                taken: std::mem::take(&mut form.taken),
            });
        }
        self.close_poll_form();
    }

    /// The poll was sent, or was not. A failed one stays in the form.
    pub(super) fn settle_poll_form(&mut self, txn_id: Uuid, result: &Result<(), ApiError>) {
        let Some(form) = self.polls.form.as_mut() else {
            return;
        };
        let Some(sending) = form.sending.take_if(|sending| sending.txn_id == txn_id) else {
            return;
        };
        let Err(err) = result else {
            self.polls.form = None;
            return;
        };
        if !may_have_arrived(err) {
            // This request posted nothing, so the poll may go anywhere. An
            // earlier one may still have arrived, and keeps its place and ID.
            form.taken = sending.taken;
            return;
        }
        // The server will not send an unconfirmed ID again, whatever happened
        // to it. The user has been told to look in the room first.
        form.attempt =
            (!is_unconfirmed(err)).then(|| (sending.room.clone(), sending.poll, sending.txn_id));
        form.sent_to = Some((sending.room, sending.target));
    }

    pub(crate) fn poll_form_view(&self, width: usize) -> PopupContent {
        let Some(form) = self.polls.form.as_ref() else {
            return ("New poll".to_owned(), Vec::new(), None);
        };
        let hint = Style::default().fg(self.colors.input_hint);
        let mut body = PopupBody::new(width);
        let target = form.target();
        if target.reply_to.is_some() {
            body.push_text("Sent as a reply.", hint);
        }
        if target.thread_root.is_some() {
            body.push_text("Sent in a thread.", hint);
        }
        if form.open_thread.is_some() && target.thread_root != form.open_thread {
            body.push_text("Not sent in the thread that is open now.", hint);
        }
        if let Some(error) = &form.error {
            body.push_text(error.clone(), Style::default().fg(self.colors.status));
        }
        for field in form.fields() {
            let focused = form.field == field;
            let label_style = if focused {
                Style::default()
                    .fg(self.colors.selected_room)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let text = |label: String, value: &str, placeholder: &'static str| {
                let mut spans = vec![RichSpan::new(format!("{label}: "), label_style)];
                if value.is_empty() && !focused {
                    spans.push(RichSpan::new(placeholder, hint));
                } else {
                    spans.push(RichSpan::new(shown(value), Style::default()));
                }
                if focused {
                    // Typing goes at the end, so that is where the cursor is.
                    spans.push(RichSpan::new("_", label_style));
                }
                spans
            };
            let setting = |label: &str, value: String| {
                let value = if focused {
                    format!("< {value} >")
                } else {
                    value
                };
                vec![
                    RichSpan::new(format!("{label}: "), label_style),
                    RichSpan::new(value, Style::default()),
                ]
            };
            let start = body.lines.len();
            match field {
                Field::Question => {
                    body.push(text("Question".to_owned(), &form.question, "required"));
                }
                Field::Answer(index) => {
                    let placeholder = if index < MIN_ANSWERS {
                        "required"
                    } else {
                        "optional"
                    };
                    let value = form.answers.get(index).map_or("", String::as_str);
                    body.push(text(format!("Answer {}", index + 1), value, placeholder));
                }
                Field::Results => {
                    let value = match form.kind {
                        PollKind::Disclosed => "shown while people vote",
                        PollKind::Undisclosed => "hidden until the poll ends",
                    };
                    body.push(setting("Results", value.to_owned()));
                    if form.kind == PollKind::Undisclosed {
                        body.push_text(
                            "Votes are not anonymous: people in the room can find out who voted \
                             for what.",
                            hint,
                        );
                    }
                }
                Field::Choices => {
                    body.push(setting(
                        "Answers each person may choose",
                        form.choices().to_string(),
                    ));
                }
                Field::Send => {
                    let marker = if focused { "> " } else { "  " };
                    body.push_text(format!("{marker}[ Send poll ]"), label_style);
                }
            }
            if focused {
                body.focus_from(start);
            }
        }
        let title = format!(
            "New poll in {}  ({} next, Up back, {} close)",
            form.room_title,
            self.shortcuts.submit.label(),
            self.shortcuts.clear_input.label(),
        );
        (title, body.lines, body.focus)
    }
}
