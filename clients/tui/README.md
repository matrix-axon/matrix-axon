# axon-tui

Terminal client for the Axon API.

## Install

Debian and Ubuntu: `sudo apt install axon-tui` from the Axon apt repository.
Fedora and RHEL 10: the `.rpm` on the GitHub Release.
macOS uses Homebrew and Windows uses winget.
The commands are in [Installing Axon](../../docs/install.md#terminal-client-axon-tui).

## Run

Start Axon first, then run:

```bash
cargo run -p axon-tui -- --base-url http://127.0.0.1:8080
```

Options:

```bash
--base-url URL      Axon server URL, default http://127.0.0.1:8080
--account-id UUID   Restrict account and room views to one Axon account
--token TOKEN       Axon bearer token
```

The bearer token is read from `--token`, then `AXON_TOKEN`, then
`[server].bearer_token` in the config file. Empty token values are ignored.
The server URL is read from `--base-url`, then `AXON_BASE_URL`, then
`[server].base_url`, then the loopback default.

## What works today

- Lists rooms returned by `GET /v1/rooms`.
- Shows the latest timeline page for the selected room.
- Appends live events from `/v1/ws` for the selected room.
- Shows each room's unread badge from the server's notification count, the same number the web client shows, so reactions, joins, leaves and edits never raise one.
- Hides most state events by default, while still showing room membership changes such as joins and leaves.
- Sends messages to the selected room (`POST /v1/.../send`).
- Edits the selected message (`PUT /v1/.../events/{event_id}`).
- Redacts the selected message (`DELETE /v1/.../events/{event_id}`).
- Reacts to the selected message with an emoji (`POST /v1/.../events/{event_id}/reactions`).
- Uploads and sends a local file to the selected room with `/send <path> [caption]` (`POST /v1/.../media/uploads` then `POST /v1/.../send-media`), with filesystem Tab completion and drag-and-drop: dropping a file into the terminal window fills in its path.
- Withdraws the current user's reactions by redacting their reaction events.
- Shows polls and their results, votes in them, and starts and ends them (`/poll`, `/vote`, ADR 0155), when the Axon server supports polls. A vote is not anonymous, even in a poll whose results are hidden until it ends.
- Replies to a message (`/reply`, `r`) and starts a thread from one (`/thread`, `t`), sending with `reply_to`/`thread_root` on `POST .../send` (ADR 0032). Renders a reply-context preview line above a replying event and a `↳ N replies` badge on thread roots, resolved from the loaded slice with cross-window fallback lookups.
- Logs Matrix accounts in through Axon's lifecycle API (Axon resolves the homeserver server-side), with masked password entry.
- Logs active accounts out while retaining their archived data.
- Multi-account panel and account filtering, with keyboard navigation and search across Accounts, Rooms, and Messages.
- Own messages appear in a distinct configurable color.
- Renders Matrix `formatted_body` HTML for timeline messages when present, with sanitized support for common inline and block formatting.
- Renders image and sticker thumbnails inline, with an explicit larger preview for the selected image.
- Syncs per-room message drafts across devices through Axon's device-state API (M12): a draft typed here appears on the user's other clients within about a second, survives restarts, and clearing or sending it clears it everywhere. Each install mints a device UUID on first run, stored in `device-id` next to the config file.
- Syncs per-room read markers across devices through the same API: reading a room here clears its unread badge on the user's other clients, and a room read elsewhere clears here at once. Markers only move forward — a stale marker from an offline device never clears a badge.
- Tracks unread threads: thread roots show a bold `N new` count with a latest-reply preview, and the `/unreadthreads` picker (`Alt-T`) lists every thread with unseen replies across rooms and jumps straight into its panel. Opening the thread panel is what marks a thread read; unseen replies are found both live and, via the room read marker, on room entry after a restart.

## Not Yet Implemented

These are client-side gaps, not API gaps — the Axon API already supports them (e.g. `POST .../rooms/knock` and `POST .../rooms`); the TUI just doesn't drive them yet. See `docs/client-parity.md` for the full cross-client picture.

## Commands

Type `/help` or `/?` in the entry line to show a popup with available commands. Type `/shortcuts` to see all keyboard shortcuts. To send a message beginning with `/` instead of running a command, type an extra leading slash; for example, `//help` sends `/help`. Slash-command responses that do not fit in the entry box open in a scrollable popup instead. Popups are dismissed with `Esc`.

| Command                                 | Behavior                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| plain text                              | Send a message to the current room.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `//<text>`                              | Send a message beginning with a literal `/`; for example, `//help` sends `/help`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| `/login [user] [password] [homeserver]` | Log in a Matrix account. Usernames accept `@user:domain`, `user:domain`, or `user@domain`; typing the homeserver host (e.g. `@user:matrix.domain`) is rejected with a hint naming your canonical Matrix ID. The optional third argument overrides homeserver resolution — e.g. `/login @user:example.com pw matrix.example.com` (a bare host gains `https://`; pass an explicit scheme for loopback, e.g. `http://localhost:8008`). The inline password is a single token; for a password with spaces, omit it (and optionally give the homeserver after the Matrix ID, e.g. `/login @user:example.com hs.example.com`) to type it at the hidden prompt. Missing fields are prompted for and passwords are always masked. After a new or reactivated unverified login, the TUI offers a masked recovery-key prompt; submit an empty value or press `Esc` to skip it.                                                                                                                                                                                                                                                                     |
| `/logout [user]`                        | Log out an active account while retaining its archive. Accepts `@user:domain`, `user:domain`, `user@domain`, or a unique localpart; Tab/Shift-Tab cycles matches. If legacy duplicate rows share one Matrix ID, completion selects them by account UUID. Prompts for `[y/N]` confirmation unless `display.confirm_logout = false`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `/recover [user]`                       | Import Secure Backup and cross-signing keys for an active account, then retry decryption of stored messages. The optional target uses the same Matrix-ID, localpart, UUID, and Tab/Shift-Tab selection rules as `/logout`; when only one active account matches it is selected automatically. The recovery key is accepted only at the masked prompt, never inline. Submit an empty value or press `Esc` to cancel. Completion reports 4S secret-storage import separately from device verification, the backup snapshot/action, and stored-message re-decryption counts (selected, attempted, decrypted, still pending, and any timeout). Import or verification does not prove history recovery; missing or malformed results show as unavailable. Completion waits for any open popup or prompt to end; all waiting results then appear together in completion order. `/status` retains the latest attempt per account with its completion time for this TUI session.                                                                                                                                                                 |
| `/backup enable [user]`                 | Originate or kick megolm key backup for a **verified** active account (`POST …/backup/enable`). Same account targeting and Tab/Shift-Tab cycling as `/recover`. The recovery key is accepted only at the masked prompt, never inline. Empty Enter omits the key (kick-upload only); `Esc` cancels. Unverified accounts are refused before the key is sent. Success copy reports `backup_action` (`enabled` / `joined` / `already_uploading` / `export_pending` / `failed`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `/delete [user]`                        | Permanently delete an account and its local Axon data. Accepts `@user:domain`, `user:domain`, `user@domain`, or a unique localpart; Tab/Shift-Tab cycles matches. If legacy duplicate rows share one Matrix ID, completion selects them by account UUID. Deletion requires typing `YES` in all caps at the confirmation prompt.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/room <room>` (`/switch` alias)        | Switch visible rooms by list number, room id, canonical alias, display name, or shortened alias.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `/pin [room]`, `/unpin [room]`          | Pin or unpin a room as a Matrix `m.favourite` (pin to top of the list). Writes `PUT`/`DELETE …/tags/m.favourite`. Default is the selected room. Also on `p` / `Shift-p`. Leftover `[display] pinned_rooms` migrate once; the homeserver wins if it already has any favourite.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/account <account>`                    | Filter rooms by Matrix ID, localpart, or the number shown in the account list. Account `0` (or `all`) shows all accounts.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `/keyword [add\|remove <keyword>]`      | List the account's notification keywords, or add or remove one. A keyword can be several words, ignores case, and may use the wildcards `*` and `?`. It notifies in every room that is not muted. Uses the account filter when one account is selected, otherwise the only active account. Needs a server with keyword support.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/packs`                                | List the account's emoji and sticker packs, and switch each one on or off in every room with `Enter` or `Space`. A pack that is switched on can be used everywhere in apps that send custom emoji and stickers, which this client cannot do yet. Uses the account filter when one account is selected, or the only active account. `r` reads the list again and `Esc` closes it. Quitting before a switch is saved prints which ones were left. Needs an Axon server with pack management.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `/status`                               | Show Axon connectivity, the current account filter, and all accounts as `logged in` or `logged out`, plus each account's megolm-backup snapshot (homeserver existence, this-device uploading, backup state, 4S secret-storage state). 4S `enabled` is not "history keys imported." Also show each account's latest recovery attempt from this TUI session, with its UTC completion time and full result, including failures. Logout retains the result; deleting the account or restarting the TUI clears it.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/event <event_id>`                     | Show a compact status-line summary of one event in the selected account.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `/whoami`                               | Show your Matrix ID, profile display name, and this Axon session's Matrix device id (and device display name when the homeserver has one) for the selected room's account.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `/verify [device_id\|@user]`            | With no argument, list your other Matrix devices and verify the one you pick (`Enter`). `r` retries the list, `p` leaves `/verify ` in the composer so you can paste an id, and `Esc` closes the list. `/verify <device_id>` and `/verify @user:server` start immediately. Tab still completes other users in the selected room. An incoming request opens on its own and asks first: `y` accepts it here, `n` declines it on all your devices, and `Esc` leaves it for another device to accept, and does not ask again. These keys do nothing for the first second, in case you were typing. The list stays hidden until this session's device id is known, and `r` then checks the account list again. `r` and `p` are also listed in `/shortcuts`. Both letters are exact lowercase. Caps Lock and Num Lock still count; Shift, Ctrl, and Alt do not. A refresh keeps the list on screen until the new one arrives. Enter verifies the account the list was opened for. A verification that is already in progress is left as it is.                                                                                                 |
| `/identity`                             | Open the selected room's identity warnings. Choose a warning with Up or Down and acknowledge it with Enter.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `/whereami`                             | Show room information for the selected room, including aliases, member counts, encryption, access rules, room version, upgrade links, and configured power levels. The member section shows the roster available to Axon, snapshot coverage, and each member’s resolved power level. Scroll toward the end to load more, or use the find shortcut to search by display name or Matrix ID.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `/space [name]`                         | Browse the rooms in your current space, or a named joined space: joined rooms, and unjoined ones named from the space directory with their join rule, member count, and where the answer came from. Without an argument it uses the focused space header, then the selected room when it is a space, then the space the selected room sits under in the sidebar, so from an ordinary room it lists that room and its siblings. Up/Down select; reaching the last row loads the next 50, up to 1,000. The find shortcut (Ctrl-F by default) filters the loaded children by name, alias, or Matrix ID. Enter opens a joined room, or previews an unjoined one from Axon's room summary; Enter again joins it through the link's servers with the space's account, and Esc goes back. Opening asks Axon to read the space directory, and the header shows that read's progress. The popup refreshes itself on Axon's notifications, reconnect, and the refresh shortcut. Tab completes space names.                                                                                                                                         |
| `/send <path> [caption]`                | Upload a local file and send it to the current room, with an optional caption. `<path>` Tab-completes against the filesystem; dragging a file into the terminal window also fills it in (quoted or backslash-escaped paths from the drop are unescaped automatically). Honors a pending `/reply` or open thread the same way a plain send does. A video or audio file goes as `m.video` or `m.audio` when the server supports those kinds, and as a file otherwise; if the server can't say which it supports, nothing is sent and the line comes back. A file over the account's advertised upload limit (100 MiB when the server advertises none, and never more than 100 MiB) is refused before it is read. A failed `/send` comes back in the entry line with its reply or thread target, so Enter retries it. A send that got no answer may still arrive; retrying it within 10 minutes does not post it twice.                                                                                                                                                                                                                     |
| `/poll [question]`                      | Start a poll in the current room. A form asks for the question, 2 to 20 answers, whether results show while people vote, and how many answers each person may choose. `Enter` moves to the next row and sends only on the last one, because a sent poll cannot be edited from Axon. `Up`/`Down` move between rows, and `Left`/`Right` change a setting. `Esc` closes the form and keeps it: `/poll` without a question opens it again, as it does after a failed send. Honors a pending `/reply` or `/thread`, and an open thread panel. `Esc` gives a pending target back to your next message, and a poll that may already have been sent keeps its own unless you choose another.                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `/leave`, `/part`                       | Leave the selected room after `[y/N]` confirmation. The room list refreshes from Axon after the homeserver accepts the leave.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/forget [room]`                        | Forget the selected room, or a room resolved like `/room <room>`, after `[y/N]` confirmation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/invite <user>`                        | Invite a Matrix user ID to the selected room.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/kick <user> [reason]`                 | Kick a Matrix user ID from the selected room after `[y/N]` confirmation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `/ban <user> [reason]`                  | Ban a Matrix user ID from the selected room after `[y/N]` confirmation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `/unban <user> [reason]`                | Unban a Matrix user ID from the selected room after `[y/N]` confirmation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `/react [emoji]`                        | React to the selected message, or the most recent displayed message when none is selected. With an emoji or shortcode such as `/react +1`, send immediately; without one, open the selector.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `/unreact`                              | Withdraw one of your reactions from the selected or most recent displayed message. A sole reaction is withdrawn immediately; Tab cycles when several exist.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `/vote`                                 | Open the selected poll, or the newest one on screen when the selected message is not a poll. `Up`/`Down` choose an answer, and scroll past the first and last ones, and `Enter` votes for it; when a poll allows several answers, `Space` marks them and `Enter` sends the marked ones. Voting again replaces your vote. `w` withdraws it, `e` ends the poll after a `[y/N]` question (your own polls, and any poll where you may redact other people's messages), and `Esc` closes. The popup also names who voted for what, except in a poll whose results are hidden until it ends. Also on the `open_poll` shortcut (default `p`) in the message list.                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `/reply`                                | Reply to the selected or most recent displayed message.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `/thread`                               | Start a thread from the selected or most recent displayed message.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `/unreadthreads`, `/ut`                 | Open the unread-thread picker: threads with unseen replies across all rooms, with sender/body previews. `Enter` jumps to the thread and opens its panel; `Esc` closes. Also on the `unread_threads` shortcut (default `Alt-T`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/pending`                              | Open the pending-invite inbox. The rooms title appends ` · N invites` when the filtered count is above zero. Enter accepts, the `reject_invite` shortcut (default `r`) rejects after a `[y/N]` confirm, and Esc closes. Selectable room rows stay joined rooms.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/shortcuts`                            | Show active keyboard shortcuts from the config file.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `/help`, `/?`                           | Show available slash commands.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `/refresh` (`/rooms` alias)             | Refresh accounts, room information, the room list, and pending invites, and redraw the terminal display.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `/quit`                                 | Exit.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `/join <room>`                          | Join a room by id (`!room:server`), alias (`#alias:server`), or a `matrix.to` / `matrix:` link (`POST …/rooms/join`). Uses the account filter when one account is selected, otherwise the only active account; with several accounts and no filter, asks for `/account` first. Refreshes the room list and opens the room when it is listed. If that list is behind the join, the TUI watches for a few seconds and opens the room from the next list that contains it, including two delayed reads, unless another room is chosen or another room action starts. A `504` means the homeserver has not answered: the command does not retry and does not report success or failure until one of those lists contains the room. An open prompt keeps the selected room and the entry line until it ends. A failed or still-unanswered join puts `/join` back when the composer is empty, using the argument the user typed so a link keeps its `via` hints. The watch ends if no covering list arrives before its cap. A `504` whose room list cannot be read says the result is unknown. An action that does not start leaves the watch. |

Room switching is forgiving. For a room with canonical alias
`#test:example.com`, all of these can match:

```text
/room 1
/room test
/room #test
/room test:example.com
/room #test:example.com
```

Use Tab to complete slash commands, `/room` room names, selected-room users for
`/invite`, `/kick`, `/ban`, and `/unban`, and emoji names after
`/react`; it also cycles active accounts for `/logout`, `/recover`, `/backup enable`, and `/account`, plus all
client-visible accounts for `/delete`, and cached selected-room member user IDs for
`/invite`, `/kick`, `/ban`, and `/unban` when those members are already known locally.
Tab on `/verify` completes those room members too.
A bare `/verify` does not: Enter opens the device picker, and a device id is typed or pasted as the argument.
Use Shift-Tab to cycle backward through matching options. When several
visible rooms match `/room`, completion advances to their
longest common prefix and lists the remaining suffixes. Enter reports an
ambiguity until the text identifies one room. While Tab completion is partial,
Enter keeps the command open instead of submitting it. A unique Tab match is
replaced with that room's canonical alias or room ID.

`/send <path>`'s path argument also Tab-completes against the filesystem the
same way, advancing to the longest common prefix or cycling matches; a
completed directory keeps a trailing `/` so completion can continue into it.
Dropping a file into the terminal window fills in its path directly (real
bracketed-paste support, not just tolerated keystrokes), including a path the
terminal wraps in quotes or backslash-escapes.

### Encryption and identity warnings

When Axon cannot decrypt a message, the timeline shows the reason the server recorded.
If the sender withheld the key because Axon's device is unverified, select the room's account and use `/verify` or `/recover`.

The room and composer display an identity warning when an Axon account in a joined encrypted room observes a member's cross-signing master key change.
Axon needs to have seen the member's earlier identity on that account.
Run `/identity` to open the warnings Axon has observed.
Select a row with Up or Down, then press Enter to take the action shown for that row.
The popup stays open so you can review the outcome or select another warning.
Use Tab to complete a verb and Tab or Shift-Tab to cycle matching member IDs for that verb when using the slash-command forms.
Use `/identity accept @user:server` for a member you have never verified.
Use `/identity withdraw-verification @user:server` to accept the changed identity of a previously verified member and withdraw their verified status.
If a warning changes before you acknowledge it, review the latest warning before retrying.
You can keep sending while a warning is present.

If an account’s own Matrix identity changes, its rooms show an alert in the timeline title that points to `/status`.
There, find the affected account and use `/verify` with another device or `/recover` with its recovery key.

## Spaces

Joined Matrix spaces appear as expandable groups in the Rooms pane, followed by an Ungrouped section.
Groups start expanded; focus a space header and press Enter or Space to toggle it for this session.
Enter/Space keeps the open timeline and draft attached to the current room when a group is collapsed.
While navigating the Rooms pane, Left collapses the space containing the selected room or focused header, expands the next nonempty group, and opens its first room.
After the last space it opens the first Ungrouped room; if no room follows, focus stays on the collapsed header.
Right expands the current space; from a header it also enters that group's first room.
If membership is still loading, focus stays on the destination header until its first room is known; further navigation cancels that pending switch.
Headers use `[+]` / `[-]`, child rooms are indented, and only room rows receive `/room` numbers.
The containing space header stays above scrolled children when the pane has room for both the header and selected row.
A `*` marks the open room while a space header has focus.

Favorites sort first within each group, followed by the selected `/sort` order.
`/filter fav` shows a flat favorites list.
Name and unread filters temporarily reveal matching children without changing the session's collapse choices.
An explicit collapse hides that group even under those filters, until the filter changes or the group is expanded again.
Collapse and expand choices made under a name or unread filter are temporary; clearing it restores the session choices.
A `/room` target by name, ID, or alias can open a collapsed child and reveal its parent; numeric targets name the visible room rows.
Ctrl-N/P skips headers and follows visible room rows.

Alt-Up/Down moves a focused space header.
The pin shortcut (`p` by default) on a header moves that space to the top of the instance's complete space order, including when an account filter is active.
Space pinning changes order rather than setting a Matrix favorite tag; move it down again with Alt-Down.
The order is saved to this Axon instance and shared with its other clients, including the web space picker.
The `toggle_space`, `move_space_up`, and `move_space_down` shortcuts are configurable.
An account filter limits Alt-Up/Down moves while preserving other accounts' order.
A failed save keeps the pending order visible and retries with backoff; the pane heading indicates an unsaved/unavailable order.
An unset order uses space titles until the first explicit move.

Room titles use the room name, canonical alias, server-calculated display name, then room ID (ADR 0118).
Unnamed groups and DMs use the same server naming rules, including service-member exclusion and empty-room wording.
Calculated names update live and work with `/room`, Tab completion, name filters, and alphabetical sorting.
The TUI does not fetch member lists to calculate titles.
Older servers and rooms awaiting the server's first reconciliation sweep fall back to room ID when no name or alias is available.

Space membership loads in the background for visible roots and a small lookahead.
The sidebar pages Axon's local `space/hierarchy` with `enrich=false`, so groups can include more than 1,000 child links without requesting homeserver discovery.
The four-worker pool allows 100 children per page, at most 200 pages, 2 MiB per response, 16 MiB overall, and 60 seconds per walk.
Previously loaded membership invalidated by live updates is refreshed through the same bounded pool, even off screen.
Startup waits for saved root order and the first group's membership before opening the top room, after loading its read markers and drafts.
Empty or failed groups are skipped; a 30-second selection deadline falls back to the first currently available room rather than leaving startup stuck.
Explicit room navigation during startup takes precedence over that automatic choice.
Until those reads complete, rooms remain accessible in the provisional Ungrouped section.
A failed or incomplete walk marks the root `(incomplete; retrying)` and keeps its last complete grouping.
On an initial failure, joined rooms remain accessible under provisional Ungrouped.
Only a complete walk can remove old child links.
Retries start from the first page after 30, 60, 120, then 240 seconds.
A byte-total, per-page size, or page-count failure starts at 240 seconds, and the 60-second walk deadline stays on the ladder.
A complete walk clears that count.
`/refresh` retries immediately and clears it.
A relationship change retries immediately while the count is below the cap, and keeps the wait at the cap.
At the cap, child-link changes do not abort the in-flight walk or extend its wait.
A successful walk then schedules one follow-up.
An older server without `space/hierarchy` shows the same incomplete marker; upgrade Axon to load space membership.
Live `m.space.child` updates invalidate the affected group, and reconnect refreshes both membership and saved order.
An account without joined spaces retains the flat room list.
Only joined child rooms with an active relationship are displayed, and a room with multiple parents belongs to the first space in root order.
Spaces with confirmed membership and no joined rooms assigned to them are hidden.
Loading or failed spaces remain visible; filters and collapse do not make a space empty.
Joined subspaces remain roots; recursive navigation, space creation, and cross-listing are deferred.

Rooms that only hold image packs are left out of the room list, room switching, search by room name, and unread threads.
One still opens from a `/join` link, a search result, or `/space`, and is listed while it is open.
A space with no other joined rooms is hidden until one of them is open.
`/unpin` also finds a pinned one by name, or by the start of its name when no listed room matches that.

## Keyboard Shortcuts

Defaults:

| Shortcut   | Behavior                                                                                                                     |
| ---------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `Ctrl-Tab` | Cycle focus: Input → Accounts → Room List → Message List when multiple accounts are active.                                  |
| `Ctrl-N`   | Next room (always active).                                                                                                   |
| `Ctrl-P`   | Previous room (always active).                                                                                               |
| `Alt-N`    | Next account filter when multiple accounts are active.                                                                       |
| `Alt-P`    | Previous account filter when multiple accounts are active.                                                                   |
| `Alt-U`    | Toggle unread filter: show only rooms with unread messages. The Rooms pane heading changes to `Rooms (Unread)` while active. |
| `Alt-T`    | Open the unread-thread picker (same as `/unreadthreads`).                                                                    |
| `Ctrl-J`   | Next displayed message (always active).                                                                                      |
| `Ctrl-K`   | Previous displayed message (always active).                                                                                  |
| `Ctrl-C`   | Quit.                                                                                                                        |

When focus is on the **Room List** or **Message List**, the focused pane border is highlighted:

| Shortcut              | Behavior                                                              |
| --------------------- | --------------------------------------------------------------------- |
| `Up` / `Down`         | Navigate items in the list.                                           |
| `PageUp` / `PageDown` | Page through items.                                                   |
| `Ctrl-F`              | Start a search (`shortcuts.find`); type a query and press `Enter`.    |
| `n`                   | Next search match (no wrap).                                          |
| `N`                   | Previous search match (no wrap).                                      |
| `v`                   | In Message List, open a larger preview of the selected image message. |
| `Enter` or `Esc`      | Return focus to Input.                                                |

When the **room information** popup (`/whereami`) is open:

| Shortcut                    | Behavior                                                                                         |
| --------------------------- | ------------------------------------------------------------------------------------------------ |
| `Ctrl-F` (`shortcuts.find`) | Search members by display name or Matrix ID, ignoring case and Latin accents.                    |
| `Up` / `Down`               | Scroll the popup, including while the search prompt is open.                                     |
| `PageUp` / `PageDown`       | Scroll by a page, including with custom page bindings.                                           |
| `Enter`                     | Keep the query and leave the prompt.                                                             |
| `Esc`                       | Clear the query. Press `Esc` again to close the popup. An empty prompt closes the popup at once. |

Scroll toward the last loaded member to fetch another page.
The roster shows whether the full list is available, is being fetched, or is unavailable.
Reopening the popup for the same room restores its query and scroll position.
Room metadata that Axon has yet to observe reads as unknown until it can confirm the missing state.

When the **space** popup (`/space`) is open:

| Shortcut                    | Behavior                                                                                                                                       |
| --------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `Ctrl-F` (`shortcuts.find`) | Filter loaded children by name, alias, or Matrix ID.                                                                                           |
| `Up` / `Down`               | Select a child. Selecting the last loaded child loads the next page. These still move while the filter prompt is open.                         |
| `PageUp` / `PageDown`       | Move the selection by eight children, including the configured page keys.                                                                      |
| `Enter`                     | In the filter prompt, keep the filter and leave the prompt. Otherwise open a joined room, or preview an unjoined one; in the preview, join it. |
| `Esc`                       | Leave the preview, then clear the filter. Press `Esc` again to close the popup. An empty filter prompt closes the popup at once.               |

The filter works like the room information popup's member filter: matching ignores case and Latin accents, the query stays in the title, and the header shows how many loaded children match.
It narrows only the children loaded so far. With a filter, selecting the last match loads the next page, and so does `Down` when nothing matches, so you can keep searching a large space.
Opening `/space` again starts from the full list.

Unjoined children and the preview come from Axon's space-directory cache, kept apart from the rooms you have joined.
Each discovered value says whether it came from the space directory or a room summary, and when.
A room whose encryption the homeserver did not report reads "unknown", never unencrypted.
Joining or opening a child never happens while you browse; only Enter does it.

Room information opens immediately, and its five reads fill in independently.
"Advertised aliases" come from room state; "Aliases on your homeserver" are only those maintained by the selected account's homeserver, not a federation-wide list.
Directory publication is scoped to that same homeserver.
A stale homeserver answer stays visible with its last-answer time, refresh progress, and any failure or retry deadline.
An unknown encryption snapshot stays unknown; only a homeserver-confirmed absence reads "not encrypted".
Restricted join rules name their required rooms by canonical alias when known for the same account, falling back to room IDs otherwise.
An open popup refreshes metadata, member counts, and homeserver details on their `room_details.changed` notifications, and all sources on reconnect or the configured refresh shortcut.
Membership changes refresh the loaded roster after a short debounce; tombstones and redactions refresh the upgrade links.
Successful reads do not poll.
Failed HTTP reads retry independently with a delay of 30 seconds, doubling to four minutes; closing the popup cancels the reads and retries.
Closing preserves the failure history, so a repeated failure after reopening keeps its longer retry delay; reopening itself retries immediately.
Servers without detail notifications update these snapshots on reopen, reconnect, or explicit refresh.

When the **Search Results** popup is open:

| Shortcut              | Behavior                                                      |
| --------------------- | ------------------------------------------------------------- |
| `Up` / `Down`         | Select the previous or next result.                           |
| `PageUp` / `PageDown` | Page through results.                                         |
| `Home` / `End`        | Jump to the first or last result.                             |
| `s`                   | Cycle newest-first, oldest-first, or relevance ordering.      |
| `g`                   | Toggle ungrouped results or room grouping.                    |
| `Enter`               | Jump to the selected result in the room timeline.             |
| `r`                   | Reply to the selected result, after jumping to it.            |
| `t`                   | Start a thread from the selected result, after jumping to it. |

When focus is on the **Input** pane:

| Shortcut              | Behavior                                                                                    |
| --------------------- | ------------------------------------------------------------------------------------------- |
| `Enter`               | Submit the entry line (sends a message or runs a slash command).                            |
| `Esc`                 | Clear the entry line and abort any pending action or message selection.                     |
| `PageUp` / `PageDown` | Page through messages without changing focus.                                               |
| `e`                   | Edit the selected message (pre-fills the input; `Esc` to cancel).                           |
| `d`                   | Redact the selected message immediately.                                                    |
| `Shift-R`             | React to the selected message: type an emoji name, `Tab` to cycle matches, `Enter` to send. |
| `Shift-U`             | Withdraw one of your reactions from the selected message; `Tab` cycles when several exist.  |
| `p`                   | Open the selected poll to vote in it, end it or see who voted (same as `/vote`).            |
| `r`                   | Reply to the selected message.                                                              |
| `t`                   | Start a thread from the selected message.                                                   |
| `Ctrl-A`, `Home`      | Move to start of the entry line.                                                            |
| `Ctrl-E`, `End`       | Move to end of the entry line.                                                              |
| `Left` / `Right`      | Move within the entry line.                                                                 |
| `Up` / `Down`         | Select the previous or next timeline message for editing.                                   |
| `Backspace`           | Delete before the cursor.                                                                   |
| `Delete`              | Delete after the cursor.                                                                    |
| `Ctrl-U`              | Kill line (erase all typed text).                                                           |
| `Tab`                 | Complete a slash command, room name, or emoji (during reaction entry).                      |

## Configuration

On first run, `axon-tui` creates a default config file at:

```text
$XDG_CONFIG_HOME/axon-tui/config.toml
```

If `XDG_CONFIG_HOME` is unset, it uses:

```text
~/.config/axon-tui/config.toml
```

The app repairs older config files by adding missing default keys on startup.

Example:

```toml
[shortcuts]
next_room = "ctrl-n"
previous_room = "ctrl-p"
quit = "ctrl-c"
complete = "tab"
submit = "enter"
clear_input = "esc"
backspace = "backspace"
cursor_start = "ctrl-a"
cursor_end = "ctrl-e"
cursor_left = "left"
cursor_right = "right"
edit_previous = "up"
edit_next = "down"
media_preview = "v"
message_down = "ctrl-j"
message_up = "ctrl-k"
message_page_up = "pageup"
message_page_down = "pagedown"
reply = "r"
thread = "t"
edit_message = "e"
redact_message = "d"
react_message = "shift-r"
unreact_message = "shift-u"
open_poll = "p"
unread_threads = "alt-t"
focus_next = "ctrl-tab"

[colors]
border = "gray"
selected_room = "cyan"
unread_count = "yellow"
message_sender = "green"
own_message_sender = "light-cyan"
input_hint = "dark-gray"
status = "cyan"
background = "default"
# accounts_foreground = "default"
# rooms_foreground = "default"
# messages_foreground = "default"
# input_foreground = "default"
# accounts_background = "default"
# rooms_background = "default"
# messages_background = "default"
# input_background = "default"
# popup_background = "default"

[display]
debug = false
show_state_events = false
message_density = "normal"
input_lines = 1
confirm_logout = true
```

Supported key forms include `ctrl-n`, `ctrl-j`, `ctrl-k`, `ctrl-tab`, `tab`,
`enter`, `esc`, `backspace`, `home`, `end`, `up`, `down`, `left`, `right`,
`pageup`, `pagedown`, `space`, `r`, `t`, `shift-r`, `shift-u`.

Supported color names are `black`, `red`, `green`, `yellow`, `blue`, `magenta`,
`cyan`, `gray`, `dark-gray`, `light-red`, `light-green`, `light-yellow`,
`light-blue`, `light-magenta`, `light-cyan`, `white`, and `default` (terminal
default color).

Set `display.show_state_events = true` to show all state events in room
timelines. When it is `false`, membership events such as joins, leaves, bans,
and invites are still shown.

Set `display.message_density` to choose how messages are laid out. The default
is `"normal"`: the sender and timestamp sit on their own line and the message
begins on the next line, indented to align under the sender; the sender is the
display name when known, otherwise the full Matrix ID such as
`@alice:example.com`. Set it to `"dense"` to put the sender, timestamp, and
message start on one line (wrapped lines align under the body); the sender is
shortened to the display name or bare `@localpart` (no homeserver).

Set `display.input_lines` to control the height of the command/entry box.
The default is `1`; set it higher for composing multi-line messages.

Set `display.confirm_logout = false` to skip the `[y/N]` confirmation prompt
and log out immediately. The default is `true`.

Set `display.debug = true` to show Matrix event IDs in the command/entry box
status text. The default is `false`, which hides those event codes.

Set `colors.own_message_sender` to control the color used for the sender label
on messages you sent. Defaults to `"light-cyan"` to distinguish them from other
senders (controlled by `colors.message_sender`).

Set `colors.background` to apply a uniform background color to all panes.
Defaults to `"default"`, which leaves the terminal's own background unchanged.

For finer control, each pane has an independent foreground and background color
setting: `accounts_foreground`, `rooms_foreground`, `messages_foreground`, and
`input_foreground` control the base text color of uncolored content in each
pane; `accounts_background`, `rooms_background`, `messages_background`, and
`input_background` override the pane background. Per-pane background settings
fall back to `colors.background` when not specified; per-pane foreground
settings fall back to the terminal default. Named foreground colors (such as
`border` and `message_sender`) always take precedence over the pane foreground.

Set `colors.popup_background` to control the background color of all popups
(`/help`, `/shortcuts`, `/whereami`, `/status`). Defaults to
`colors.background` when not specified.

The default config file includes four ready-to-use commented-out themes
(Dracula, Nord, Solarized Dark, and Paper Light) that can be activated by
uncommenting the relevant lines and commenting out the Default theme block.

Set `display.search_wrap = false` to make search stop at the end/beginning of
the list instead of wrapping around. The default is `true`.

Pane widths (set interactively with `Alt-Left`/`Alt-Right` in the accounts or
rooms panel, or `Alt-Up`/`Alt-Down` for input height) are session-only by
default. Run `/saveconfig` to persist the current `input_lines`,
`accounts_panel_width`, and `rooms_panel_width_adj` to the config file. The
saved values appear in `[display]` and are restored on the next launch.

Run `/editconfig` to open the config file directly in your `$EDITOR`. If
`$EDITOR` is not set, `nano` is used on macOS/Linux and `notepad` on Windows.
The TUI suspends while the editor is open and reloads the config automatically
when the editor exits. Server URL and bearer-token changes take effect on the
next launch.

Whenever axon-tui rewrites the config, it preserves supported settings and
comments. Unsupported options are retained as commented-out lines with an
explanatory comment immediately above them instead of being deleted.

## Media

Image messages and stickers reserve a fixed six-row thumbnail card below their
caption. The TUI renders a thumbnail only when that complete card is visible,
so terminal graphics cannot overlap adjacent message text while scrolling.
With Message List focused, select an image and press `v` (configurable as
`shortcuts.media_preview`) to open a larger popup preview.

Media is requested from Axon's account-scoped `/v1/media` proxy only when it is
visible or explicitly previewed. Downloads, image decoding, EXIF orientation,
resizing, and terminal-protocol encoding run as bounded background work so room
navigation and input remain responsive. Decoded images are dimension-checked
and downscaled before caching. The client keeps at most 16 decoded images and
32 encoded terminal images, runs at most four media workers, and rejects media
responses larger than 20 MiB. Kitty and iTerm2 are selected from safe terminal
environment hints; half-block rendering is the portable fallback. Set
`AXON_IMAGE_PROTOCOL` to `kitty`, `sixel`, `iterm2`, or `halfblocks` to override
detection without running a terminal capability query.

### Sixel rendering

Sixel graphics are not ordinary text cells. Terminals and multiplexers can drop
the graphics layer even though axon-tui's text-cell buffer has not changed, so
ratatui may otherwise skip repainting an image it believes is still present.
Inside tmux, axon-tui retransmits visible Sixel thumbnails every five seconds,
and does the same for an open Sixel preview. This keeps images visible, but the
retransmission may cause a brief flicker.

Possible workarounds:

- Use halfblocks inside tmux for the most reliable, flicker-free rendering:
  `AXON_IMAGE_PROTOCOL=halfblocks axon-tui`.
- If tmux's status refresh is triggering the disappearance, disable its periodic
  update with `tmux set -g status-interval 0`. This affects the whole tmux
  server; set a nonzero interval later to restore automatic status updates.
- If automatic cell-size detection is unavailable or inaccurate, set the
  terminal's character-cell size explicitly, for example
  `AXON_FONT_SIZE=9x18 axon-tui`. The format is width-by-height in pixels.
- Set `AXON_NO_IMAGE_QUERY=1` to disable startup terminal queries. Unless an
  explicit protocol and usable font size are supplied, this falls back to
  halfblocks.

Windows Terminal supports the cell-size query used by axon-tui. In tmux, the
query and Sixel output require `allow-passthrough`; axon-tui enables it for the
current pane at startup.

## Formatted Messages

When an event includes Matrix HTML formatting (`content.format =
"org.matrix.custom.html"` and `content.formatted_body`), the TUI sanitizes it
and renders a small terminal-friendly subset: bold, italic, inline code, links,
block quotes, lists, paragraphs, line breaks, and preformatted code blocks.
Unsupported HTML is stripped, and the TUI falls back to plain `body` if the
formatted content produces no displayable text.

## Indexed search ordering

`/search` requests newest-first results across all matching messages before pagination.
The search results sort shortcut (`s` by default) cycles newest-first, oldest-first, and relevance by starting again at page one in the selected server order.
Room grouping remains a local display option and is retained through a sort change.
This requires a server supporting `GET /v1/search?sort=newest|oldest|relevance`; the server must include the date-sort support introduced in server PR [599](https://github.com/matrix-axon/matrix-axon/pull/599).
Upgrade the server together with the client: older servers may ignore `sort`, leaving results in relevance order even when the TUI displays a date-sort selection.

The interactive `/search` form includes **Sort** (newest first, oldest first, relevance) and **Group** (none, room) choices.
Use Tab/Down or Shift+Tab/Up to select a field, then Left/Right/Space to change its choice before pressing Enter.
New searches default to newest first with no grouping; editing results retains the selected sort and grouping.
Room grouping applies to loaded results and, in relevance order, ranks rooms by their best hit while retaining the server ranking within each room.

Editing a search while a sort refresh is pending keeps the form, unsent edits, and editing status visible when that refresh succeeds or fails.
