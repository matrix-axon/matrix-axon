//! Image packs (MSC2545, ADR 0156): which rooms only hold packs, and `/packs`,
//! which lists an account's packs and switches them on or off in every room.
//!
//! The popup reads the list when it opens, and again when a live frame says
//! that a pack, a joined room or the enabled list changed, after a reconnect,
//! and on `r`. Nothing is kept after it closes, except switches that are still
//! being saved: those finish, and a failure is then said on the entry line.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use uuid::Uuid;

use super::bootstrap::BootstrapOutcome;
use super::keywords::shown;
use super::{App, Mode, PopupKind, Status};
use crate::api::{ApiError, AxonClient, ImagePackDto, ImagePacksDto, RoomDetailSource, RoomDto};
use crate::keymap::plain_letter;
use crate::wrap::{rich_lines_to_spans, wrap_rich_lines, RichSpan};

/// Whether the room only holds image packs: MSC4476's unstable and proposed
/// types, and the one gomuks uses. Such a room is left out of the room list,
/// room switching and everything unread (ADR 0156 section 2), but it still
/// opens from a link or a search result.
pub(crate) fn is_pack_room(room: &RoomDto) -> bool {
    matches!(
        room.room_type.as_deref(),
        Some("com.beeper.image_pack" | "m.image_pack" | "fi.mau.msc2545.image_pack")
    )
}

/// The `account_data.changed` types that change what `/packs` shows.
fn is_pack_account_data(event_type: &str) -> bool {
    matches!(
        event_type,
        "m.image_pack.rooms" | "im.ponies.emote_rooms" | "im.ponies.user_emotes"
    )
}

/// How a pack is addressed. An empty state key is a valid one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PackKey {
    room_id: String,
    state_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowId {
    /// The legacy personal pack, which is offered everywhere and has no switch.
    Personal,
    Pack(PackKey),
}

/// A switch the user has set that Axon has not confirmed.
#[derive(Debug, Clone)]
struct PackWrite {
    account_id: Uuid,
    key: PackKey,
    enabled: bool,
    title: String,
}

/// A finished `/packs` request.
#[derive(Debug)]
pub(crate) enum ImagePacksOutcome {
    Read {
        request: u64,
        /// [`ImagePacks::writes_done`] for the account when the read began.
        writes_done: u64,
        /// `None` from a server that cannot manage packs.
        result: Result<Option<ImagePacksDto>, ApiError>,
    },
    /// The write at the front of the queue finished.
    Written(Result<(), ApiError>),
}

#[derive(Debug, Default)]
pub(crate) struct ImagePacks {
    popup: Option<PackPopup>,
    /// Sent one at a time, in order: each is a read and two writes at the
    /// homeserver under one lock. The front one is in flight.
    writes: VecDeque<PackWrite>,
    /// How many have finished, by account.
    writes_done: HashMap<Uuid, u64>,
    requests: u64,
}

#[derive(Debug)]
struct PackPopup {
    account_id: Uuid,
    /// The server said it can manage packs. Asked again after a reconnect.
    supported: bool,
    unsupported: bool,
    list: Option<ImagePacksDto>,
    /// The read in flight.
    reading: Option<u64>,
    /// Something changed since the last read began.
    dirty: bool,
    read_error: Option<String>,
    /// Every switch that failed since the last key that changes something, as
    /// several can be waiting to be saved.
    write_errors: Vec<String>,
    selected: Option<RowId>,
    /// Where the selection was, for when its row goes away.
    position: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Section {
    Own,
    Rooms,
    Unavailable,
}

impl Section {
    fn heading(self) -> &'static str {
        match self {
            Self::Own => "Your packs",
            Self::Rooms => "From your rooms",
            Self::Unavailable => "Not available now",
        }
    }
}

struct PackRow {
    id: RowId,
    section: Section,
    title: String,
    /// The room's title, when `detail` names it.
    place: Option<String>,
    detail: String,
    enabled: bool,
    saving: bool,
}

/// Whether the server can manage packs, asked unless it already said so.
async fn can_manage_packs(client: &AxonClient, supported: bool) -> Result<bool, ApiError> {
    if supported {
        return Ok(true);
    }
    match client.get_capabilities().await {
        Ok(capabilities) => Ok(capabilities.image_pack_management),
        Err(error) if error.is_missing_route() => Ok(false),
        Err(error) => Err(error),
    }
}

impl PackWrite {
    fn describe(&self) -> String {
        let state = if self.enabled { "on" } else { "off" };
        format!("switching {state} {}", self.title)
    }
}

impl ImagePacks {
    /// Another account's switch, as if it had been sent.
    #[cfg(test)]
    pub(crate) fn queue_for_test(&mut self, account_id: Uuid) {
        self.writes.push_back(PackWrite {
            account_id,
            key: PackKey {
                room_id: "!other:hs".to_owned(),
                state_key: String::new(),
            },
            enabled: true,
            title: "Other".to_owned(),
        });
    }

    fn writes_done_for(&self, account_id: Uuid) -> u64 {
        self.writes_done.get(&account_id).copied().unwrap_or(0)
    }
}

impl App {
    fn pack_account_name(&self, account_id: Uuid) -> &str {
        self.accounts
            .accounts
            .iter()
            .find(|account| account.account_id == account_id)
            .map_or("this account", |account| account.user_id.as_str())
    }

    /// The switches that quitting leaves unsaved, to print once the terminal
    /// is the shell's again. The first has been sent, so it may still be saved.
    pub(crate) fn unsaved_image_packs_report(&self) -> Option<String> {
        let writes = &self.image_packs.writes;
        if writes.is_empty() {
            return None;
        }
        let mut report = "axon-tui quit before these image pack switches were saved:".to_owned();
        for (index, write) in writes.iter().enumerate() {
            report.push_str(&format!(
                "\n  {} for {}{}",
                write.describe(),
                self.pack_account_name(write.account_id),
                if index == 0 {
                    " (may still be saved)"
                } else {
                    ""
                },
            ));
        }
        Some(report)
    }

    /// `/packs`, for the account filter or the only active account.
    pub(crate) fn open_image_packs(&mut self) {
        let account_id = match self.single_account_id("/packs") {
            Ok(account_id) => account_id,
            Err(message) => {
                self.status = Status::from(message);
                return;
            }
        };
        self.image_packs.popup = Some(PackPopup {
            account_id,
            supported: false,
            unsupported: false,
            list: None,
            reading: None,
            dirty: true,
            read_error: None,
            write_errors: Vec::new(),
            selected: None,
            position: 0,
        });
        self.open_popup(PopupKind::ImagePacks);
        self.start_image_pack_read();
    }

    pub(crate) fn close_image_packs(&mut self) {
        self.image_packs.popup = None;
    }

    fn open_image_pack_popup(&mut self) -> Option<&mut PackPopup> {
        if self.mode != Mode::Popup(PopupKind::ImagePacks) {
            return None;
        }
        self.image_packs.popup.as_mut()
    }

    fn start_image_pack_read(&mut self) {
        let request = self.image_packs.requests + 1;
        // The list would be out of date by the time a switch is saved, and
        // saving one always asks for another read.
        let saving =
            self.image_packs.popup.as_ref().is_some_and(|popup| {
                popup.list.is_some() && self.saves_packs_for(popup.account_id)
            });
        let Some(popup) = self.open_image_pack_popup() else {
            return;
        };
        if !popup.dirty || popup.reading.is_some() || saving {
            return;
        }
        popup.dirty = false;
        popup.reading = Some(request);
        let (account_id, supported) = (popup.account_id, popup.supported);
        let writes_done = self.image_packs.writes_done_for(account_id);
        self.image_packs.requests = request;
        let client = self.client.clone();
        self.spawn_bootstrap(async move {
            let result = match can_manage_packs(&client, supported).await {
                Ok(true) => client.image_packs(account_id).await.map(Some),
                Ok(false) => Ok(None),
                Err(error) => Err(error),
            };
            BootstrapOutcome::ImagePacks(ImagePacksOutcome::Read {
                request,
                writes_done,
                result,
            })
        });
    }

    fn saves_packs_for(&self, account_id: Uuid) -> bool {
        self.image_packs
            .writes
            .iter()
            .any(|write| write.account_id == account_id)
    }

    pub(crate) fn apply_image_packs_outcome(&mut self, outcome: ImagePacksOutcome) {
        match outcome {
            ImagePacksOutcome::Read {
                request,
                writes_done,
                result,
            } => self.apply_image_pack_read(request, writes_done, result),
            ImagePacksOutcome::Written(result) => self.apply_image_pack_write(result),
        }
    }

    fn apply_image_pack_read(
        &mut self,
        request: u64,
        writes_done: u64,
        result: Result<Option<ImagePacksDto>, ApiError>,
    ) {
        let Some(account_id) = self
            .image_packs
            .popup
            .as_ref()
            .map(|popup| popup.account_id)
        else {
            return;
        };
        // A switch saved since this read began may be missing from it, and is
        // no longer in the queue to be shown over it.
        let stale = writes_done != self.image_packs.writes_done_for(account_id);
        let Some(popup) = self
            .image_packs
            .popup
            .as_mut()
            .filter(|popup| popup.reading == Some(request))
        else {
            return;
        };
        popup.reading = None;
        popup.read_error = None;
        match result {
            Ok(Some(list)) => {
                popup.supported = true;
                popup.unsupported = false;
                if stale {
                    popup.dirty = true;
                } else {
                    popup.list = Some(list);
                }
            }
            Ok(None) => {
                popup.unsupported = true;
                popup.list = None;
            }
            Err(error) => popup.read_error = Some(error.to_string()),
        }
        self.start_image_pack_read();
    }

    fn start_image_pack_write(&mut self) {
        let Some(write) = self.image_packs.writes.front().cloned() else {
            return;
        };
        let client = self.client.clone();
        self.spawn_bootstrap(async move {
            let PackWrite {
                account_id,
                key,
                enabled,
                ..
            } = write;
            let result = client
                .set_image_pack_enabled(account_id, &key.room_id, &key.state_key, enabled)
                .await;
            BootstrapOutcome::ImagePacks(ImagePacksOutcome::Written(result))
        });
    }

    fn apply_image_pack_write(&mut self, result: Result<(), ApiError>) {
        let Some(write) = self.image_packs.writes.pop_front() else {
            return;
        };
        *self
            .image_packs
            .writes_done
            .entry(write.account_id)
            .or_default() += 1;
        self.start_image_pack_write();
        let failure = result.err().map(|error| {
            // No answer, from the homeserver or from Axon itself, does not mean
            // the change was refused.
            let unanswered = error.is_gateway_timeout() || matches!(error, ApiError::Request(_));
            // The account filter may have changed since.
            format!(
                "{} failed for {}: {error}{}",
                write.describe(),
                self.pack_account_name(write.account_id),
                if unanswered {
                    "; it may still take effect"
                } else {
                    ""
                },
            )
        });
        let popup = self
            .open_image_pack_popup()
            .filter(|popup| popup.account_id == write.account_id);
        match (popup, failure) {
            (Some(popup), failure) => {
                if let Some(failure) = failure {
                    popup.write_errors.push(failure);
                } else if let Some(list) = popup.list.as_mut() {
                    set_listed(list, &write.key, write.enabled);
                }
                popup.dirty = true;
            }
            // Said once no command owns the entry line.
            (None, Some(failure)) => self.held_notices.push_back(failure),
            (None, None) => {}
        }
        self.start_image_pack_read();
    }

    /// Something that `/packs` shows changed for this account.
    fn note_image_packs_changed(&mut self, account_id: Uuid) {
        if let Some(popup) = self
            .open_image_pack_popup()
            .filter(|popup| popup.account_id == account_id)
        {
            popup.dirty = true;
            self.start_image_pack_read();
        }
    }

    /// `room_details.changed`: a pack changed, or the account joined or left a
    /// room that may have some. Either frame covers the whole account.
    pub(crate) fn note_image_pack_sources(
        &mut self,
        account_id: Uuid,
        sources: &[RoomDetailSource],
    ) {
        if sources.iter().any(|source| {
            matches!(
                source,
                RoomDetailSource::ImagePacks | RoomDetailSource::SpaceGraph
            )
        }) {
            self.note_image_packs_changed(account_id);
        }
    }

    pub(crate) fn note_image_pack_account_data(&mut self, account_id: Uuid, event_type: &str) {
        if is_pack_account_data(event_type) {
            self.note_image_packs_changed(account_id);
        }
    }

    /// Frames may have been missed, and the server may have been upgraded.
    pub(crate) fn note_image_packs_reconnect(&mut self) {
        if let Some(popup) = self.open_image_pack_popup() {
            popup.supported = false;
            // A read from before would answer for the old connection.
            popup.reading = None;
            popup.dirty = true;
            self.start_image_pack_read();
        }
    }

    pub(crate) fn refresh_image_packs(&mut self) {
        if let Some(popup) = self.open_image_pack_popup() {
            popup.write_errors.clear();
            popup.dirty = true;
            self.start_image_pack_read();
        }
    }

    pub(crate) fn handle_image_packs_key(&mut self, key: KeyEvent) {
        if self.shortcuts.submit.matches(key) || plain_letter(key, ' ') {
            self.toggle_selected_pack();
        } else if key.code == KeyCode::Up {
            self.move_pack_selection(-1);
        } else if key.code == KeyCode::Down {
            self.move_pack_selection(1);
        } else if key.code == KeyCode::PageUp || self.shortcuts.message_page_up.matches(key) {
            self.move_pack_selection(-8);
        } else if key.code == KeyCode::PageDown || self.shortcuts.message_page_down.matches(key) {
            self.move_pack_selection(8);
        } else if plain_letter(key, 'r') {
            self.refresh_image_packs();
        }
    }

    fn move_pack_selection(&mut self, delta: isize) {
        let rows = self.image_pack_rows();
        let Some(current) = self.sync_pack_selection(&rows) else {
            return;
        };
        let next = current.saturating_add_signed(delta).min(rows.len() - 1);
        if let Some(popup) = self.image_packs.popup.as_mut() {
            popup.selected = Some(rows[next].id.clone());
            popup.position = next;
        }
    }

    fn toggle_selected_pack(&mut self) {
        let mut rows = self.image_pack_rows();
        let Some(index) = self.sync_pack_selection(&rows) else {
            return;
        };
        let row = rows.swap_remove(index);
        let Some(popup) = self.image_packs.popup.as_mut() else {
            return;
        };
        popup.write_errors.clear();
        let RowId::Pack(key) = row.id else {
            popup
                .write_errors
                .push(format!("{} is always on", row.title));
            return;
        };
        let account_id = popup.account_id;
        let writes = &mut self.image_packs.writes;
        // One that has not been sent yet is taken back instead.
        let waiting = writes
            .iter()
            .skip(1)
            .position(|write| write.account_id == account_id && write.key == key);
        if let Some(waiting) = waiting {
            writes.remove(waiting + 1);
            return;
        }
        writes.push_back(PackWrite {
            account_id,
            key,
            enabled: !row.enabled,
            title: row.title,
        });
        if writes.len() == 1 {
            self.start_image_pack_write();
        }
    }

    /// Keep the selection on its pack, or near where that was. Returns its row.
    fn sync_pack_selection(&mut self, rows: &[PackRow]) -> Option<usize> {
        let popup = self.image_packs.popup.as_mut()?;
        let index = popup
            .selected
            .as_ref()
            .and_then(|selected| rows.iter().position(|row| &row.id == selected))
            .unwrap_or(popup.position.min(rows.len().saturating_sub(1)));
        popup.selected = Some(rows.get(index)?.id.clone());
        popup.position = index;
        Some(index)
    }

    /// The listed packs with the user's unsaved switches applied: their own
    /// first, then those of their rooms by room and name.
    fn image_pack_rows(&self) -> Vec<PackRow> {
        let Some(popup) = self.image_packs.popup.as_ref() else {
            return Vec::new();
        };
        let Some(list) = popup.list.as_ref() else {
            return Vec::new();
        };
        let rooms: HashMap<&str, &RoomDto> = self
            .rooms
            .rooms
            .iter()
            .filter(|room| room.account_id == popup.account_id)
            .map(|room| (room.room_id.as_str(), room))
            .collect();
        let room_title = |room_id: &str| {
            shown(
                rooms
                    .get(room_id)
                    .map_or(room_id, |room| room.title().trim()),
            )
        };
        let switch = |key: PackKey, listed: bool| {
            // The last switch set for the pack wins.
            let unsaved = self
                .image_packs
                .writes
                .iter()
                .rfind(|write| write.account_id == popup.account_id && write.key == key);
            (
                unsaved.map_or(listed, |write| write.enabled),
                unsaved.is_some(),
                RowId::Pack(key),
            )
        };
        let mut rows: Vec<PackRow> = list
            .packs
            .iter()
            .filter_map(|pack| {
                let name = pack
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(shown);
                let Some(room_id) = pack.room_id.as_deref() else {
                    return Some(PackRow {
                        id: RowId::Personal,
                        section: Section::Own,
                        title: name.unwrap_or_else(|| "Personal pack".to_owned()),
                        place: None,
                        detail: pack_detail(pack, Some("always on")),
                        enabled: true,
                        saving: false,
                    });
                };
                let key = PackKey {
                    room_id: room_id.to_owned(),
                    state_key: pack.state_key.clone()?,
                };
                let room = room_title(room_id);
                let (enabled, saving, id) = switch(key, pack.enabled);
                let (section, place) = match &name {
                    _ if pack.own => (Section::Own, None),
                    Some(_) => (Section::Rooms, Some(room.clone())),
                    // Its title is the room's.
                    None => (Section::Rooms, None),
                };
                let detail = pack_detail(pack, place.as_deref());
                Some(PackRow {
                    id,
                    section,
                    title: name.unwrap_or(room),
                    place,
                    detail,
                    enabled,
                    saving,
                })
            })
            .collect();
        rows.sort_by_cached_key(|row| {
            let place = match &row.id {
                RowId::Pack(key) if row.section == Section::Rooms => {
                    room_title(&key.room_id).to_lowercase()
                }
                _ => String::new(),
            };
            // Packs that look alike keep their order, and so their numbers.
            let key = match &row.id {
                RowId::Pack(key) => (key.room_id.clone(), key.state_key.clone()),
                RowId::Personal => Default::default(),
            };
            (
                row.section != Section::Own,
                place,
                row.title.to_lowercase(),
                key,
            )
        });
        rows.extend(list.unavailable.iter().map(|pack| {
            let (enabled, saving, id) = switch(
                PackKey {
                    room_id: pack.room_id.clone(),
                    state_key: pack.state_key.clone(),
                },
                true,
            );
            PackRow {
                id,
                section: Section::Unavailable,
                title: room_title(&pack.room_id),
                place: None,
                detail: if pack.joined {
                    "deleted, or has not synced yet".to_owned()
                } else {
                    "you are not in its room".to_owned()
                },
                enabled,
                saving,
            }
        }));
        number_lookalikes(&mut rows);
        rows
    }

    /// The open popup's title, lines, and the lines to keep in view.
    pub(crate) fn image_packs_view(
        &mut self,
        width: usize,
        page_size: usize,
    ) -> (String, Vec<Line<'static>>, Option<Range<usize>>) {
        let title = format!(
            "Image packs  ({} switch on/off, r refresh, {} close)",
            self.shortcuts.submit.label(),
            self.shortcuts.clear_input.label(),
        );
        let width = width.max(1);
        let rows = self.image_pack_rows();
        let selected = self.sync_pack_selection(&rows);
        let Some(popup) = self.image_packs.popup.as_ref() else {
            return (title, Vec::new(), None);
        };
        let mut lines: Vec<Line<'static>> = Vec::new();
        let push = |lines: &mut Vec<Line<'static>>, spans: Vec<RichSpan>| {
            lines.extend(
                rich_lines_to_spans(wrap_rich_lines(vec![spans], width, width))
                    .into_iter()
                    .map(Line::from),
            );
        };
        let plain = |text: String| vec![RichSpan::new(text, Style::default())];
        let hint = Style::default().fg(self.colors.input_hint);
        let account = self.pack_account_name(popup.account_id);

        if popup.unsupported {
            push(
                &mut lines,
                plain(format!(
                    "No packs for {account}: this Axon server cannot manage them yet; update it to use /packs."
                )),
            );
            return (title, lines, None);
        }
        push(&mut lines, plain(format!("Packs for {account}")));
        push(
            &mut lines,
            vec![RichSpan::new(
                "A pack that is switched on can be used in every room, in apps that send custom emoji and stickers. This one cannot yet.",
                hint,
            )],
        );
        let errors: Vec<String> = popup
            .write_errors
            .iter()
            .cloned()
            .chain(
                popup
                    .read_error
                    .as_ref()
                    .map(|error| format!("Could not read the packs: {error}. Press r to retry.")),
            )
            .collect();
        // Shown under the selected pack, which is always in view.
        if selected.is_none() {
            for error in &errors {
                push(&mut lines, plain(error.clone()));
            }
        }
        let Some(list) = popup.list.as_ref() else {
            if popup.read_error.is_none() {
                push(&mut lines, plain("Loading packs…".to_owned()));
            }
            return (title, lines, None);
        };
        if rows.is_empty() {
            push(
                &mut lines,
                plain("No packs yet. Packs in the rooms you join are listed here.".to_owned()),
            );
        }
        let mut focus = None;
        let mut section = None;
        for (index, row) in rows.iter().enumerate() {
            let start = lines.len();
            if section != Some(row.section) {
                section = Some(row.section);
                lines.push(Line::from(""));
                push(
                    &mut lines,
                    vec![RichSpan::new(
                        row.section.heading(),
                        Style::default().add_modifier(Modifier::BOLD),
                    )],
                );
            }
            let is_selected = selected == Some(index);
            let style = if is_selected {
                Style::default()
                    .fg(self.colors.selected_room)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let mut spans = vec![
                RichSpan::new(
                    format!(
                        "{} [{}] ",
                        if is_selected { ">" } else { " " },
                        if row.enabled { "x" } else { " " },
                    ),
                    style,
                ),
                RichSpan::new(row.title.clone(), style),
                RichSpan::new(format!(" · {}", row.detail), hint),
            ];
            if row.saving {
                spans.push(RichSpan::new(" (saving…)", hint));
            }
            push(&mut lines, spans);
            if is_selected {
                for error in &errors {
                    push(&mut lines, plain(error.clone()));
                }
                // The first pack brings the lines above the list with it.
                let whole = index == 0 && lines.len() <= page_size;
                focus = Some(if whole { 0 } else { start }..lines.len());
            }
        }
        if list.partial {
            lines.push(Line::from(""));
            push(
                &mut lines,
                plain("There are more packs than are listed here.".to_owned()),
            );
            // The last pack brings this with it.
            if let Some(focus) = focus.as_mut() {
                if selected == rows.len().checked_sub(1) && lines.len() - focus.start <= page_size {
                    focus.end = lines.len();
                }
            }
        }
        (title, lines, focus)
    }
}

/// Number the packs that would otherwise have the same title in the same
/// place, such as two unnamed packs of one room. What else a row says can
/// change, so it does not tell them apart.
fn number_lookalikes(rows: &mut [PackRow]) {
    let look = |row: &PackRow| (row.section, row.title.clone(), row.place.clone());
    let mut totals: HashMap<_, usize> = HashMap::new();
    for row in rows.iter() {
        *totals.entry(look(row)).or_default() += 1;
    }
    let mut numbers: HashMap<_, usize> = HashMap::new();
    for row in rows {
        let look = look(row);
        if totals[&look] > 1 {
            let number = numbers.entry(look).or_default();
            *number += 1;
            row.title = format!("{} (pack {number})", row.title);
        }
    }
}

/// Show a saved switch without waiting for the next read.
fn set_listed(list: &mut ImagePacksDto, key: &PackKey, enabled: bool) {
    for pack in &mut list.packs {
        if pack.room_id.as_ref() == Some(&key.room_id)
            && pack.state_key.as_ref() == Some(&key.state_key)
        {
            pack.enabled = enabled;
        }
    }
    if !enabled {
        list.unavailable
            .retain(|pack| pack.room_id != key.room_id || pack.state_key != key.state_key);
    }
}

fn pack_detail(pack: &ImagePackDto, last: Option<&str>) -> String {
    let images = match pack.image_count {
        0 if pack.partial => "cannot be read".to_owned(),
        0 => "empty".to_owned(),
        1 => "1 image".to_owned(),
        count => format!("{count} images"),
    };
    let has = |usage: &str| pack.usage.iter().any(|listed| listed == usage);
    let usage = match (has("emoticon"), has("sticker")) {
        (true, true) => Some("emoji and stickers"),
        (true, false) => Some("emoji"),
        (false, true) => Some("stickers"),
        (false, false) => None,
    };
    let hidden = (pack.partial && pack.image_count > 0).then_some("some images left out");
    [Some(images.as_str()), usage, hidden, last]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}
