//! How a poll reads: the card and the closing row in the timeline, and the
//! body of the `/vote` popup.
//!
//! Every text comes from the server's `PollDto`. Other people wrote it, so it
//! goes through [`one_line`] and cannot add rows or move the cursor.

use std::collections::HashMap;
use std::ops::Range;

use ratatui::style::{Modifier, Style};
use ratatui::text::Line;

use crate::api::{EventDto, PollAnswerDto, PollDto, PollKind};
use crate::config::ColorScheme;
use crate::wrap::{rich_lines_to_spans, wrap_rich_lines, RichSpan};

use super::super::keywords::shown;
use super::{App, PollPopup};

/// Voters named under one answer. The rest are counted.
const VOTERS_NAMED: usize = 10;

/// Characters shown of a question or an answer, as many as the `/poll` form
/// takes. The popup is wrapped again on every frame, and wrapping gets slow much
/// faster than its text gets long, so another client's poll needs a limit.
const TEXT_SHOWN: usize = 1000;
/// Characters shown of a name, or of an answer, that shares its line with others.
const NAME_SHOWN: usize = 100;

/// Another person's text on one line and cut to `limit` characters, with nothing
/// in it that could move the cursor or reorder the line.
fn one_line(text: &str, limit: usize) -> String {
    let mut line = String::new();
    let mut left = limit;
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        let mut chars = word.chars();
        line.extend(chars.by_ref().take(left));
        if chars.next().is_some() {
            return format!("{}…", shown(line.trim_end()));
        }
        left = left.saturating_sub(word.chars().count() + 1);
    }
    if line.is_empty() {
        "(blank)".to_owned()
    } else {
        shown(&line)
    }
}

fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn note_style(colors: &ColorScheme) -> Style {
    Style::default()
        .fg(colors.input_hint)
        .add_modifier(Modifier::ITALIC)
}

/// The answers with the most votes, once the poll has closed. None without
/// votes, and none when some votes could not be decrypted, since those could
/// change the result. The server's closing text follows the same rule.
fn top_answers(poll: &PollDto) -> Vec<&PollAnswerDto> {
    if poll.closed_at.is_none() || poll.undecryptable_count > 0 {
        return Vec::new();
    }
    let count = |answer: &PollAnswerDto| answer.count.unwrap_or(0);
    let most = poll.answers.iter().map(count).max().unwrap_or(0);
    poll.answers
        .iter()
        .filter(|answer| most > 0 && count(answer) == most)
        .collect()
}

fn voters_note(poll: &PollDto) -> String {
    match (poll.voter_count, poll.closed_at) {
        (0, None) => "No votes yet".to_owned(),
        (0, Some(_)) => "No votes".to_owned(),
        (count, _) => counted(count, "person voted", "people voted"),
    }
}

fn incomplete_note(poll: &PollDto) -> Option<String> {
    let count = u64::try_from(poll.undecryptable_count)
        .ok()
        .filter(|count| *count > 0)?;
    Some(format!(
        "Results may be incomplete. {} that may be {} could not be decrypted.",
        counted(count, "message", "messages"),
        if count == 1 { "a vote" } else { "votes" },
    ))
}

/// What to know about the poll besides its answers.
fn notes(poll: &PollDto) -> Vec<String> {
    let mut notes = Vec::new();
    if poll.closed_at.is_some() {
        notes.push(format!("Poll ended · {}", voters_note(poll)));
    } else {
        if poll.max_selections > 1 {
            notes.push(format!("Choose up to {} answers.", poll.max_selections));
        }
        if poll.kind == PollKind::Undisclosed {
            notes.push("Results are hidden until the poll ends.".to_owned());
        }
        notes.push(voters_note(poll));
    }
    notes.extend(incomplete_note(poll));
    notes
}

fn answer_spans(
    poll: &PollDto,
    answer: &PollAnswerDto,
    chosen: &[String],
    colors: &ColorScheme,
) -> Vec<RichSpan> {
    let mark = if chosen.contains(&answer.id) {
        "[x] "
    } else {
        "[ ] "
    };
    let mut result = String::new();
    if let Some(count) = answer.count {
        result.push_str(&format!(" · {}", counted(count, "vote", "votes")));
    }
    let top = top_answers(poll);
    if top.iter().any(|best| best.id == answer.id) {
        result.push_str(if top.len() == 1 {
            " · most votes"
        } else {
            " · tied for most votes"
        });
    }
    vec![
        RichSpan::new(mark, Style::default()),
        RichSpan::new(one_line(&answer.text, TEXT_SHOWN), Style::default()),
        RichSpan::new(result, Style::default().fg(colors.input_hint)),
    ]
}

/// The body of a poll's start or closing row, unwrapped. `None` for every
/// other event, and for a poll that has not been read yet.
pub(crate) fn poll_event_lines(
    event: &EventDto,
    colors: &ColorScheme,
) -> Option<Vec<Vec<RichSpan>>> {
    let note = |text: String| vec![RichSpan::new(text, note_style(colors))];
    if let Some(poll) = event.started_poll() {
        let question = format!("Poll: {}", one_line(&poll.question, TEXT_SHOWN));
        let mut lines = vec![vec![RichSpan::new(question, bold())]];
        lines.extend(
            poll.answers
                .iter()
                .map(|answer| answer_spans(poll, answer, &poll.my_answers, colors)),
        );
        lines.extend(notes(poll).into_iter().map(note));
        return Some(lines);
    }
    let poll = event.closed_poll()?;
    let question = format!("Poll ended: {}", one_line(&poll.question, TEXT_SHOWN));
    let mut lines = vec![vec![RichSpan::new(question, bold())]];
    let top = top_answers(poll);
    if let Some(best) = top.first() {
        let names: Vec<String> = top
            .iter()
            .map(|answer| {
                one_line(
                    &answer.text,
                    if top.len() == 1 {
                        TEXT_SHOWN
                    } else {
                        NAME_SHOWN
                    },
                )
            })
            .collect();
        let label = if top.len() == 1 {
            "Most votes"
        } else {
            "Tied for most votes"
        };
        lines.push(vec![RichSpan::new(
            format!(
                "{label}: {} · {}",
                names.join(", "),
                counted(best.count.unwrap_or(0), "vote", "votes")
            ),
            Style::default(),
        )]);
    }
    lines.push(note(voters_note(poll)));
    lines.extend(incomplete_note(poll).map(note));
    Some(lines)
}

/// Wrapped popup lines, and which of them hold what the keys act on.
#[derive(Default)]
pub(super) struct PopupBody {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) focus: Option<Range<usize>>,
    width: usize,
}

impl PopupBody {
    pub(super) fn new(width: usize) -> Self {
        Self {
            width,
            ..Self::default()
        }
    }

    pub(super) fn push(&mut self, spans: Vec<RichSpan>) {
        self.lines.extend(
            rich_lines_to_spans(wrap_rich_lines(vec![spans], self.width, self.width))
                .into_iter()
                .map(Line::from),
        );
    }

    pub(super) fn push_text(&mut self, text: impl Into<String>, style: Style) {
        self.push(vec![RichSpan::new(text, style)]);
    }

    pub(super) fn blank(&mut self) {
        self.lines.push(Line::default());
    }

    pub(super) fn focus_from(&mut self, start: usize) {
        self.focus = Some(start..self.lines.len());
    }
}

/// A popup's title, wrapped lines, and the lines to keep in view.
pub(crate) type PopupContent = (String, Vec<Line<'static>>, Option<Range<usize>>);

impl App {
    /// `page_size` is how many lines the popup shows at once.
    pub(crate) fn poll_popup_view(&self, width: usize, page_size: usize) -> PopupContent {
        let Some(popup) = self.polls.popup.as_ref() else {
            return ("Poll".to_owned(), Vec::new(), None);
        };
        let poll = &popup.poll;
        let mut body = PopupBody::new(width);
        body.push_text(one_line(&poll.question, TEXT_SHOWN), bold());
        for note in notes(poll) {
            body.push_text(note, note_style(&self.colors));
        }
        if popup.is_open_poll() && poll.kind == PollKind::Undisclosed {
            body.push_text(
                "Votes are not anonymous: people in this room can find out who voted for what.",
                note_style(&self.colors),
            );
        }
        if popup.confirming_end {
            let start = body.lines.len();
            body.push_text(
                "End this poll for everyone? Nobody can vote after that, and everyone sees the \
                 results. [y/N]",
                bold().fg(self.colors.status),
            );
            body.focus_from(start);
        }
        body.blank();
        let names = self.rooms.display_names.get(&popup.key.room);
        for (index, answer) in poll.answers.iter().enumerate() {
            let start = body.lines.len();
            let highlighted = popup.is_open_poll() && answer.id == popup.cursor;
            let mut spans = vec![RichSpan::new(
                if highlighted { "> " } else { "  " },
                Style::default().fg(self.colors.selected_room),
            )];
            spans.extend(answer_spans(poll, answer, popup.chosen(), &self.colors));
            if highlighted {
                for span in &mut spans {
                    span.style = span.style.add_modifier(Modifier::BOLD);
                }
            }
            body.push(spans);
            if let Some(voters) = voter_line(answer, names) {
                body.push_text(voters, note_style(&self.colors));
            }
            if highlighted && !popup.confirming_end && !popup.scrolled {
                // The first answer brings the question back with it, if both fit.
                let whole = index == 0 && body.lines.len() <= page_size;
                body.focus_from(if whole { 0 } else { start });
            }
        }
        (self.poll_popup_title(popup), body.lines, body.focus)
    }

    fn poll_popup_title(&self, popup: &PollPopup) -> String {
        let submit = self.shortcuts.submit.label();
        let mut keys = Vec::new();
        if popup.is_open_poll() {
            if popup.takes_several() {
                keys.push("Space choose".to_owned());
            }
            keys.push(format!("{submit} vote"));
            if !popup.poll.my_answers.is_empty() {
                keys.push("w withdraw".to_owned());
            }
            if popup.can_end {
                keys.push("e end poll".to_owned());
            }
        }
        keys.push(format!("{} close", self.shortcuts.clear_input.label()));
        format!("Poll  ({})", keys.join(", "))
    }
}

fn voter_line(answer: &PollAnswerDto, names: Option<&HashMap<String, String>>) -> Option<String> {
    let voters = answer.voters.as_ref().filter(|voters| !voters.is_empty())?;
    let named: Vec<String> = voters
        .iter()
        .take(VOTERS_NAMED)
        .map(|user| {
            one_line(
                names.and_then(|names| names.get(user)).unwrap_or(user),
                NAME_SHOWN,
            )
        })
        .collect();
    let total = answer
        .count
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(0)
        .max(voters.len());
    let mut line = format!("      {}", named.join(", "));
    if total > named.len() {
        line.push_str(&format!(" and {} more", total - named.len()));
    }
    Some(line)
}
