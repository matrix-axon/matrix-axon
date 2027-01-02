# Demo Coverage

A human-maintained tracker for one recurring failure mode: a capability that
took a milestone to build never reaches a demo, so it is invisible twice — it
does not appear in the videos anyone evaluating the project watches, and it is
never exercised by the demo drivers that would notice it breaking.

This is the mitigation ADR 0086 names for the fact that the videos are
regenerated **by hand** and can therefore go stale. It is review discipline, not
an enforced check. If it proves leaky, the ADR's cheapest escalation is a CI
check that a PR touching a client render path also touches this table.

This doc is not auto-generated, and it is not `docs/client-parity.md`. Parity
answers "does this client expose the capability at all?"; this answers "does a
demo actually show it, and does a driver actually walk it?" A row can be **Done**
in parity and **not covered** here.

## How to maintain this

- Update the row in the **same PR** that changes what a client renders — per
  `AGENTS.md`'s `docs/` cross-silo exception, this file can land alongside a
  change in any one silo.
- A cell names the **scene** that covers it, so the claim is checkable:
  `axon-demo-tui --scene <name>` for the TUI, and for web the leading word of a
  test title in `clients/web/e2e/demo/{desktop,mobile}.spec.ts`
  (`pnpm demo --grep rooms`).
- "Not covered" with a reason is worth more than a scene name that does not
  really exercise the thing. Several rows below are deliberately not covered,
  and say why.

**Legend:** scene name = covered · **n/a** = the client has no such capability
(see `docs/client-parity.md`) · **not covered** = the client has it and no demo
shows it.

## Coverage

| Capability                                              | TUI (`axon-demo-tui`) | Web desktop                                                                                                                   | Web mobile      |
| ------------------------------------------------------- | --------------------- | ----------------------------------------------------------------------------------------------------------------------------- | --------------- |
| Room list, with names and topics                        | `rooms`               | `rooms`                                                                                                                       | `rooms`         |
| Incoming invite inbox (Accept/Reject)                   | **not covered**       | **not covered** — demo corpus joins invitees through the appservice, so there is no standing-invite scene                     | **not covered** |
| Room list sort (ADR 0042)                               | `rooms`               | `rooms`                                                                                                                       | **not covered** |
| Room list filter: all / DMs / groups                    | `rooms`               | `rooms`                                                                                                                       | **not covered** |
| Live room-name filter (Alt-/)                           | `rooms`               | `rooms`                                                                                                                       | **not covered** |
| DM title derived from the other member                  | `rooms`               | `rooms`                                                                                                                       | `rooms`         |
| Start a DM with an encryption choice                    | **n/a**               | **not covered** — recorded scenes use rooms from the demo corpus                                                              | **not covered** |
| Timeline text, sender names, day separators             | `timeline`            | `timeline`                                                                                                                    | `timeline`      |
| Formatted (HTML) messages with links                    | `timeline`            | `timeline`                                                                                                                    | `timeline`      |
| Mobile foreground and notification recovery             | **n/a**               | **n/a**                                                                                                                       | **not covered** |
| Timeline media collapse/expand                          | **n/a**               | **not covered** — tested in `timeline-media-visibility.spec.ts`; demo drivers do not invoke commands                          | **not covered** |
| Bundled URL preview text/image cards (MSC4095)          | **n/a**               | **not covered** — browser checks in `clients/web/e2e/composer-link-previews.spec.ts`                                          | **not covered** |
| Matrix-link cards (ADR 0138)                            | **n/a**               | **not covered** — demo corpus has no message linking to another event; component tests in `MatrixLinkCards.test.tsx`          | **not covered** |
| iOS pending-share recovery                              | **n/a**               | **not covered** — requires native staging/probe; browser fixture covers recovery separately                                   | **not covered** |
| Reactions (seeded badges render)                        | `timeline`            | `timeline`                                                                                                                    | `send`          |
| React to a message, then withdraw it                    | `react`               | `send`                                                                                                                        | **not covered** |
| Polls: results, voting, creating, ending (ADR 0155)     | **not covered**       | **not covered** — demo corpus has no polls; browser checks in `clients/web/e2e/polls.spec.ts`                                 | **not covered** |
| Custom reaction images (MSC4027)                        | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Standalone sticker selection and sending                | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Custom emoji packs and `/react` completion              | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Image packs in Settings (ADR 0156)                      | **n/a**               | **not covered** — Settings is not toured; browser checks in `clients/web/e2e/image-packs-settings.spec.ts`                    | **not covered** |
| Composer emoji picker and inline custom emoji           | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Reaction badge updating live from another user's react  | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Replies                                                 | `timeline`            | `timeline`                                                                                                                    | `send`          |
| Edits (`m.replace`, applied in place)                   | `threads`             | `threads`                                                                                                                     | **not covered** |
| Redactions (`[redacted]` tombstone)                     | `threads`             | `threads`                                                                                                                     | **not covered** |
| In-timeline find (Ctrl-F, n/N)                          | `threads`             | **n/a**                                                                                                                       | **n/a**         |
| Threads: open panel, read replies                       | `threads`             | `threads`                                                                                                                     | `threads`       |
| Inline images (Sixel / Kitty / iTerm2)                  | `media`               | **n/a**                                                                                                                       | **n/a**         |
| Attachment card previews and downloads                  | **n/a**               | **not covered** — no recorded attachment-preview scene                                                                        | **not covered** |
| Full-size image preview                                 | `media`               | `media`                                                                                                                       | `media`         |
| Image galleries (adjacency grouping, ADR 0081)          | **n/a**               | `media`                                                                                                                       | `media`         |
| Lightbox paging across a gallery run                    | **n/a**               | `media`                                                                                                                       | `media`         |
| Upright thumbnail of an EXIF-rotated photo              | **not covered**       | **not covered** — no corpus photo carries an orientation tag or a sender thumbnail                                            | **not covered** |
| Video poster, dimensions and duration at send time      | **n/a**               | **not covered** — no scene sends media                                                                                        | **not covered** |
| HEIC/AVIF thumbnails and PDF first pages at send time   | **n/a**               | **not covered** — no scene sends media                                                                                        | **not covered** |
| Upload percentage and stalled notice on a media send    | **n/a**               | **not covered** — no scene sends media                                                                                        | **not covered** |
| Full-text search across rooms (Tantivy)                 | `search`              | `search`                                                                                                                      | `search`        |
| Search field filters (`room:`, `all:true`)              | `search`              | `search`                                                                                                                      | `search`        |
| Search hit as a deep link into a room                   | **not covered**       | `search`                                                                                                                      | `search`        |
| Jump to a date in history                               | `jump`                | **not covered**                                                                                                               | **not covered** |
| Sending a message                                       | `send`                | `send`                                                                                                                        | `send`          |
| Deleting one's own message                              | **not covered**       | `send`                                                                                                                        | `send`          |
| Shortcuts and help popups                               | `shortcuts`           | `shortcuts`                                                                                                                   | **n/a**         |
| Spaces: picker, filtering, hierarchy (ADR 0084)         | **not covered**       | `spaces`                                                                                                                      | `rooms`         |
| Single-pane navigation and Back (ADR 0062)              | **n/a**               | **n/a**                                                                                                                       | `rooms`         |
| Room information panel                                  | **not covered**       | `rooms`                                                                                                                       | `timeline`      |
| Room information typed details (ADR 0133)               | **not covered**       | `rooms` — opens `trail-work`, which the corpus gives canonical, alternative and unadvertised aliases                          | `timeline`      |
| Unjoined space children and join preview (ADR 0133)     | **not covered**       | `discovery` — the watershed space's info panel names `salmon-count` from the space directory, and the join dialog previews it | `discovery`     |
| User information panel                                  | **n/a**               | **not covered** — no demo scene opens a timeline sender or selects a room member                                              | **not covered** |
| Unread thread picker (Alt-T)                            | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Activity dot: muted room, unread thread (#1310, #1766)  | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Search result sort / group / edit toggles               | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Sending media                                           | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Message actions: edit, redact, reply                    | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Copy message text from action bar                       | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Room actions: invite, leave, pin (M19)                  | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Pinned message previews                                 | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Account cards and profile editing                       | **n/a**               | **not covered** — Settings → Accounts is outside the recorded tour                                                            | **not covered** |
| Unsent-message recovery after restart                   | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Room settings: name, topic, avatar (M19-W6, ADR 0100)   | **n/a**               | **not covered**                                                                                                               | **not covered** |
| Trust warnings (ADR 0136)                               | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Exclude insecure devices (ADR 0136)                     | **n/a**               | **not covered** — the demo leaves the policy off                                                                              | **not covered** |
| Device verification (SAS)                               | **not covered**       | **not covered** — web UI exists; corpus has no second device                                                                  | **not covered** |
| Megolm key backup snapshot and enable (ADR 0098)        | **not covered**       | **not covered** — Settings → Accounts is not a demo scene                                                                     | **not covered** |
| Set up or reset Matrix encryption recovery (ADR 0152)   | **not covered**       | **not covered** — Settings → Accounts is outside the recorded tour                                                            | **not covered** |
| Check room-key backups before a reset (ADR 0152)        | **not covered**       | **not covered** — Settings → Accounts is outside the recorded tour                                                            | **not covered** |
| Matrix OAuth QR account acquisition                     | **n/a**               | **not covered** — demo stack has no MAS or second trusted device                                                              | **not covered** |
| Matrix OAuth QR device authorization                    | **n/a**               | **not covered** — demo stack has no MAS or second client to authorize                                                         | **not covered** |
| Matrix OAuth browser sign-in                            | **n/a**               | **not covered** — demo stack has no MAS, and the approval happens on its page                                                 | **not covered** |
| Native Sign in with Apple (iOS shell, ADR 0054)         | **n/a**               | **not covered** — the web recordings run in a browser, not the iOS shell                                                      | **not covered** |
| Sign out or change servers after push cleanup fails     | **n/a**               | **not covered** — the recordings do not exercise mobile push registration                                                     | **not covered** |
| Typing indicators and read receipts (M18)               | **not covered**       | **not covered**                                                                                                               | **not covered** |
| Inline image whose terminal encode failed (placeholder) | **not covered**       | **n/a**                                                                                                                       | **n/a**         |
| Debug overlay diagnostics (`display.debug`)             | **not covered**       | **n/a**                                                                                                                       | **n/a**         |
| Room list loading state during startup                  | **not covered**       | **not covered**                                                                                                               | **not covered** |
| State-event notices (ADR 0083)                          | **not covered**       | **not covered**                                                                                                               | **not covered** |

## Why the uncovered rows are uncovered

- **Unsent-message recovery after restart.**
  The tour makes successful foreground sends.
  `clients/web/e2e/send-outbox.spec.ts` exercises request interruption, reload, retry, and sign-out.

- **Mobile foreground and notification recovery.**
  The mobile demo stays in the foreground.
  `notification-tap-read.spec.ts` simulates a missed message and a failed request on resume, and `app.test.tsx` exercises room and thread notification taps.

- **Reply avatar spacing.**
  The reply scenes show quoted messages, but do not assert that the quoted sender's avatar stays clear of long text on mobile.
  That geometry is checked by `e2e/timeline-overflow.spec.ts`.
- **Unread thread picker.** Needs a room the viewer has fallen behind in. The
  corpus makes the viewer a member of every room from before its first message,
  so nothing is unread and the picker is empty. Covering it means teaching the
  corpus to leave a room unread, not writing a longer scene.
- **Activity dot.** The same gap. For a muted room it also needs a push rule:
  the room needs unread messages that do not notify, so the corpus would have to
  mute a room for the viewer and post into it after the viewer's last read. For
  an unread thread, the viewer would have to read a main-timeline message that
  arrived after the thread's newest reply, without opening the thread.
- **Web search result date sorting.** The `search` scenes exercise relevance ordering only.
  Server-wide newest/oldest ordering and restarting pagination when changing sort remain **not covered** by the recordings.
- **Web search result context.** The `search` scenes leave **Show context** off.
- **Search result sort / group / edit toggles.** These remain uncovered.
  TUI search defaults to server-wide newest-first ordering, and changing its sort restarts pagination while retaining room grouping.
  The interactive search form also offers relevance sorting and initial room grouping; these choices remain uncovered.
  The `search` scene exercises the default ordering but does not toggle it or verify a match outside the first relevance page.
  A dedicated scene should wait for the refreshed results before continuing.
  Keeping an edited search form open while a pending sort refresh completes also remains uncovered.
- **Sending media, the remaining message actions, room actions.** These mutate
  the world. They are safe against the disposable local stack and worth adding;
  they are simply not written yet. `react` shows the pattern the rest should
  follow: script the _undo_ as well, so the scene leaves the room as it found it
  and its assertions stay honest on a second run — a react-only scene passes
  vacuously the second time, on the badge the first run left behind.
- **Popup bounds in narrow web panes.**
  Narrow room panes use a compact “+” action button and omit the redundant Sort caption while retaining its accessible label.
  The Rooms menu stays right-aligned when its controls wrap, and reaction sender tooltips and read-receipt lists fit their message column.
  Message actions wrap within narrow headers, and long-press labels stay inside the action bar.
  Read-receipt dismissal is ready before the popup paints, including an immediate Escape after opening.
  These bounds are **not covered** by the recordings; `clients/web/e2e/popup-bounds.spec.ts` exercises narrow tablet and phone layouts plus the wider mobile presentation.
- **Nested spaces in the web picker.**
  The `spaces` scene selects populated top-level spaces.
  Expand a branch and select a nested space in a future recording to show the colored connectors, descendant membership, and shared-room unread counts.
  Toggle the space names and resize the named pane on a wider display.
  Reload to show that expanded branches return.
- **Nested space browsing in Room Information.**
  The `discovery` scene shows direct children and a join preview.
  A future recording can show **Browse subspaces**, following a breadcrumb through an unjoined space and opening a joined room from the results.
  Open the browser from the space rail with a touch hold or from the desktop context menu to show the direct entry point.

- **Empty spaces in the web picker.**
  Confirmed empty roots stay hidden during background refreshes, while unknown and failed roots remain available.
  The `spaces` scene demonstrates populated spaces but does not exercise empty-root hiding or restoration after a membership update.
- **Favourite reorder and space order.**
  Durable `m.favourite` reorder and the instance `space_order` rail are not shown in a scene.
- **Image pack rooms.**
  The corpus has no room that only holds image packs, so the recordings do not show that Axon leaves one out of the room list.
  `stores/rooms.test.ts`, `RoomList.test.tsx` and `RoomPage.messaging.test.tsx` cover the web client.
- **Low priority and room notification modes.**
  No scene marks a room low priority, so the room list's low-priority separator is not recorded.
  Room Information's **Room list** and **Notifications** sections, and `/lowpriority`, `/direct`, `/notify`, `/mute`, and `/unmute`, are not shown either.
  Nor is the room list's row menu, opened by right-click or a long press, or **Matrix account notifications**, keywords included, under Settings → Notifications.
  A future recording can mute a busy room from that menu and move another below the separator.
- **TUI notification keywords.** No scene runs `/keyword`; `app/tests/keywords.rs` covers its requests and entry-line text.
- **TUI recovery results.** There is no recovery/backup scene.
  `/recover` reports 4S import, device verification, the backup snapshot/action, and stored-message re-decryption counts with any timeout.
  Focused HTTP, lifecycle, and terminal rendering tests cover these results, including delayed responses, malformed optional observations, multiple completions behind another popup or prompt, and replay of the latest session result per account through `/status`; the recordings do not.
- **TUI and web ended-session notices (ADR 0154).** The demo homeserver never ends a session, so neither client shows its notice.
- **TUI and web trust warnings.** The demo data has neither withheld keys nor identity replacements, so it does not show the decryption reasons, room warnings, or own-identity alerts.
  The web demo does not show the **Exclude insecure devices** status on account cards, the impact review, or trust-refused messages and withdrawal before retry.
  The web timeline's outgoing **Room key withheld** badge also needs a recipient with an excluded device.
  The demo corpus has no message encrypted by a device belonging to another sender, so it does not show the web sender-mismatch warning (ADR 0147).
- **Device verification.** Needs a second device to verify against, which the
  corpus does not stand up.
- **Matrix OAuth QR account acquisition.** Needs MAS and a second trusted
  Matrix device; the demo stack provides neither.
- **Matrix OAuth QR device authorization.** Needs MAS and a second Matrix
  client to authorize; the demo stack provides neither.
- **Matrix OAuth browser sign-in.** Needs MAS, and the approval happens on
  its page rather than in a client; the demo stack has no MAS.
- **Native Sign in with Apple.** The Apple sheet exists only in the iOS
  shell, with a real Apple Account on a signed, entitled build; the web
  recordings drive a browser, and a simulator recording would still need a
  signed-in Apple Account and a server that has linked it.
- **Room list loading state.** The panel names the startup stage it is on
  (ADR 0093) while accounts, rooms, and device state load. Against the demo
  stack all three land in well under a frame, so a scene would either catch
  nothing or have to fake a slow server. Worth revisiting if the demo ever
  runs against a seeded large-room corpus, which is also what would make it
  worth showing.
- **Failed inline encode, and the debug overlay.** Both are states a _healthy_
  run never reaches. The placeholder needs an image the terminal-graphics
  encoder rejects, or a protocol cache saturated with in-flight encodes; the
  overlay needs `display.debug = true`, which no scene sets. Covering the first
  honestly means teaching the corpus to serve a deliberately undecodable image,
  not writing a longer scene. The overlay is closer to a deliberate omission: it
  is a diagnostic surface, and a demo of it would show a screen no user is meant
  to see. Both are TUI-only — the web renders images natively with no encode
  step (see the inline-images row) and has no equivalent overlay — hence `n/a`
  rather than a gap.
- **Upright thumbnail of an EXIF-rotated photo.** A phone photo is often stored
  with sideways pixels plus an EXIF orientation tag, and bridges attach a
  sender thumbnail that keeps the pixels but drops the tag. The web client
  therefore asks the homeserver for plaintext images' thumbnails even when a
  sender thumbnail exists (Synapse applies the tag); the TUI decodes the
  original and applies the tag itself (`clients/tui/src/app/media.rs`). The
  `media` scenes render corpus photos, but none of the six in
  `smoke/local-stack/corpus/media/photos/` carries an orientation tag, and the
  corpus attaches no sender thumbnail — so a scene would look identical before
  and after the fix and prove nothing. Covering it honestly means adding a
  tagged photo, with a stripped sideways thumbnail, to the corpus, not writing
  a longer scene.
  Axon now produces upright thumbnails for eligible image sends in both encrypted and unencrypted rooms.
  A demo of generation needs to stage and send an EXIF-tagged image large enough to qualify.
- **Video poster, dimensions and duration at send time.** The web client reads
  them from the file in the browser as it sends a video ([ADR 0142](adr/0142-send-time-media-metadata-and-thumbnails.md) section 7), so only a scene that sends one can show them, and none does (see "Sending media" above).
  Such a scene would also need a corpus video the recording browser can decode: headless Chromium has no HEVC, and the poster is skipped for a codec the browser cannot decode.
  The TUI has no video decoder and sends no poster, hence `n/a`.
- **HEIC/AVIF thumbnails and PDF first pages at send time.** The same holds for
  these ([#1209](https://github.com/matrix-axon/matrix-axon/issues/1209)): the web client makes them in the browser as it sends, so only a scene that sends a HEIC, an AVIF or a PDF can show them.
  A HEIC would also need WebKit to record it, since Chromium decodes none.
  The PDF tile shows a first page that arrives with an event, so a corpus PDF with a thumbnail could show the receiving side without a sending scene.
  The TUI makes no client thumbnails (ADR 0142 section 3), hence `n/a`.
- **Typing indicators and read receipts, and a reaction badge updating live.**
  All need a second live client acting concurrently; the corpus is seeded history, not a running participant.
  The reaction case is worth distinguishing from the two rows above it:
  `timeline` covers badges that were already in the aggregate at load, and `react` covers this client reacting to itself.
  Neither exercises an `m.reaction` frame arriving over the WS for someone else's reaction, which is a different code path — the frame patches the target message's aggregate rather than being rendered as a row of its own.
- **Space children in the TUI.** `/space [name]` pages a joined space's direct children, shows the space-directory crawl, names unjoined children from it, previews one from `/discovery`, and joins it on request (ADR 0135 PR 3).
  The demo corpus already has what a scene needs: `salmon-count` is an unjoined child of the watershed space.
  No TUI pilot scene opens the popup, so the "Unjoined space children and join preview" row stays not covered in the TUI column; a scene belongs in the separate smoke-silo follow-up.
- **Paginated members in web Room Information (ADR 0137).**
  The desktop `rooms` and mobile `timeline` scenes open the panel.
  Neither scene scrolls to the member section or demonstrates searching, loading another page, loading all results, snapshot coverage, or resolved power levels.
- **Room information in the TUI.** `/whereami` renders cached room metadata, authoritative member counts, the paginated member roster with coverage and resolved power levels, and separately scoped homeserver aliases and directory publication (ADRs 0114, 0135, and 0137).
  The find shortcut searches the roster on Axon, and scrolling toward the last loaded member fetches another page.
  An open popup refreshes the named metadata, count, homeserver, or member source on `room_details.changed` and re-reads all five sources on reconnect or explicit refresh.
  Upgrade reads use timeline triggers.
  Homeserver refresh failures retain stale answers, and known-absence confirmations are distinguished from unknown state.
  Restricted join conditions prefer the same account's known canonical aliases over room IDs.
  No pilot scene opens the popup to show the member roster, server-side search, or live refresh.
- **User information on the web.** Selecting a timeline sender or a member in Room Information opens the panel.
  No demo scene does that, so both web columns stay not covered.
  The TUI has no such panel.
- **Spaces in the TUI.** The client now renders a shallow space tree with session collapse/expand, per-group favorites, and instance root ordering (ADR 0103).
  The existing `rooms` pilot does not exercise those interactions, so coverage remains a gap until the separate testing-silo follow-up (#385).
  That follow-up should also show the containing space header remaining visible while scrolling through a large group.
  Exercise top-room startup, Left/Right group navigation, and pinning a focused space to the shared first position.
  Also show confirmed empty spaces disappearing while loading and failed roots remain available.
  Sidebar membership now pages `space/hierarchy` with `enrich=false` (ADR 0135), preserving grouping when a walk fails and showing `(incomplete; retrying)` on its root.
  More than 1,000 children, incomplete walks, and recovery remain **not covered** by the pilot; focused TUI HTTP tests cover these paths without changing the smoke harness.
  Root reordering must also be demonstrated changing the web picker through the shared preference.
- **Galleries in the TUI.** The TUI has no gallery grouping, so this is `n/a` rather than a demo gap.
- **Web Favs toggle and room-list preference restoration.** The desktop `rooms` scene shows sort and category controls.
  Combining the independent Favs toggle with another filter, disabling favorite promotion, and restoring sort/name/account choices after reload remain **not covered** by the recordings.
  Sorting favorites by recent activity (**Settings → General → Rooms**), which disables Reorder, is also not shown.
  The distinct Favs toggle styling, reorder-mode reset, native link dragging, and preservation of preferences written by another tab also remain uncovered.
- **Sort, filter, and the name filter on web mobile.** The controls are all
  there and all work; they are simply the same demonstration as the desktop
  take, on a third of the screen. The mobile scenes spend their budget on what
  only mobile has — the single-pane transition, Back, the room-information
  panel, and touch-sized message actions. Worth revisiting if the mobile room
  list ever diverges from the desktop one.
- **Configurable message gestures on web mobile (ADR 0104).** The settings
  panel, direct movement of messages and panes, interactive destination reveal
  during back navigation, and reaction feedback are mobile-only behavior, but
  the current tour has no gesture-configuration scene and synthetic pointer
  input would not make the physical gesture legible in a recording.
  Gestures on individual images and loaded gallery tiles reuse the same
  feedback while retaining the existing tap-to-open viewer, so they do not add
  a distinct demo scene.
  The desktop timestamp and message double-clicks reuse the existing clipboard
  and configured-action feedback, so neither adds a distinct visual state worth
  a separate scene.
  Discoverability is deliberately deferred with the broader app work, so no
  demo scene is added in this PR.
- **Edits and redactions on web mobile.** Same reasoning: the rendering is
  identical to the desktop take, which covers it.
- **Jump to a date on web.** The client has no date-jump entry point of its own
  — the TUI's `/jump` has no web counterpart yet — so this is closer to a
  parity gap than a demo gap; see `docs/client-parity.md`.
- **State-event notices (ADR 0083).** Deliberately switched _off_ for both web
  recordings. `/createRoom` does not honour a backdated `ts`, so the newest
  event in every corpus room is the viewer's own join; at the shipped default
  every timeline would end on "Alex Marx joined the room", which reads as a
  broken client. Covering this honestly needs a corpus that ends each room on a
  message, not a longer scene.
- **In-timeline find on web.** The web client has no Ctrl-F of its own; search
  is the answer there, which the `search` scenes cover.

- **Calculated room titles in the TUI (ADR 0118).** The `rooms` scene shows an unnamed DM title.
  Unnamed non-DM groups, live hero renames, and switching by calculated title are not covered; the corpus and driver have no such scenario.

## Findings the demo scenes pinned

Things that are true of the clients, discovered by scripting them, and which a
scene now depends on:

### TUI

- `/room` resolves room IDs, aliases, and displayed titles, including server-calculated names for unnamed rooms (ADR 0118).
  The `send` scene still addresses the DM by ID (and waits on the `showing <title>` status, which names a DM by the other member); title-based switching is not covered by that driver.
- The search result view binds bare letters to its own actions (`s` sort, `g`
  group, `e` edit, `r` reply, `t` thread). A command typed while it has focus is
  not typed at all: it is read as that sequence of shortcuts. Esc first.
- Shift-J on an empty input opens the date-jump prompt, by design. Scripted
  message text must not begin with a capital J.
- The newest event in every corpus room is the viewer's own join, because
  `/createRoom` does not honour a backdated `ts`. Anything that selects "the
  last message" lands on that join, not on the last message.
- Graphics are scaled by `cells × cell size`, so the pilot must know the
  terminal's true cell size in pixels. `TIOCGWINSZ` reports zeros on many
  terminals; the answer has to come from an XTWINOPS query, which is why the
  pilot asks on the child's behalf. Guessing renders every image smaller than
  the frame around it — subtle enough to reach a finished recording.
- Sending a reaction returns the input to compose mode, so the Shift-U withdraw
  chord is typed as a bare `U` into the buffer rather than acting on the
  message. The `react` scene uses `/unreact`, which acts on the selection.

### Web

- **Search scope is the point of invocation** (ADR 0066). Opened from inside a
  room, an unqualified query searches _that room_ — so a scene that means to
  show cross-room search has to say `all:true`, and one that searches for a word
  living in another room finds nothing at all. Both web `search` scenes are
  built around this rather than around it.
- **A room-list row's rendered text contains a ticking relative timestamp**
  (`1m` → `2m`). Comparing whole-row text across a scene reports a reorder that
  never happened; the sort step compares `href` instead.
- **The overlay's result count is the server's total; `a.search-hit` is not.**
  The list auto-pages on scroll, so counting rendered hits measures where the
  list happens to be scrolled to.
- The web `search` scenes exercise the search dialog on desktop and phone.
  Its full-width query field sits below **Search** and **Close**, and result metadata wraps as needed within the vertically scrolling panel.
- **A redaction leaves a permanent tombstone row.** "Script the undo" keeps the
  _content_ out of the next run but cannot remove the row, so two mutating
  scenes must not share a room — whichever runs second opens on the other's
  "message deleted" — and a real take is recorded against a freshly seeded
  stack.
- **A touch tap still emits compatibility mouse events.** The demo's pointer
  overlay gates on `pointerType`, or the phone recording grows a desktop arrow
  cursor hovering beside the finger.
- **Mobile WebKit has no mouse wheel**, which is the correct answer — a phone
  has none either. The mobile timeline scene scrolls with a smooth-behavior
  `scrollBy` rather than pretending to a gesture it is not.
- **Message actions are hidden until the row is tapped** at phone widths, and
  Enter is not the send affordance a touch-only user has — the Send button is.

The web custom emoji picker is covered by `clients/web/e2e/custom-emoji-picker.spec.ts`, including personal and room packs, image previews, sends, withdrawals, and mobile safe-area and keyboard viewport containment in both room and thread pickers.
Composer insertion is covered by `clients/web/e2e/composer-emoji.spec.ts`: immediate standard shortcode conversion and Backspace restoration to literal text, standard and custom selection, duplicate pack names, native undo/redo, room/thread sends, room draft reload, pack removal, and touch access through the sticker picker.
No recorded demo scene covers the composer emoji picker yet.
A recorded demo scene for pack selection remains outstanding; the existing `react` scene continues to demonstrate Unicode reactions.

The desktop `shortcuts` scene opens the help overlay, which lists the shortcut for quoting composer lines.
`clients/web/e2e/composer-formatting.spec.ts` exercises the draft edit, undo and redo, and the rendered block quote.

Standalone sticker selection is covered by `clients/web/e2e/stickers.spec.ts`, including personal and room packs, room/thread sends, draft preservation, original image rendering, keyboard dismissal, and narrow viewport containment.
It is not yet shown in the recorded demo.

Standalone sticker shortcodes and discovery-error Unicode fallback are covered by `clients/web/e2e/sticker-shortcodes.spec.ts` in room and thread composers; the recorded demo does not yet show this path.

Case-insensitive sticker matching and shortcode autocomplete are covered in `clients/web/e2e/sticker-shortcodes.spec.ts`; no recorded demo scene covers them yet.

Bundled link images are covered by `clients/web/e2e/link-preview-images.spec.ts` in room and thread/caption timelines, with plain and encrypted descriptors, authenticated downloads, stable loading geometry, text/error fallback, transient-failure retry/reconnect, large plain-source thumbnails, and hostile URL/encrypted-dimension rejection.
`clients/web/e2e/composer-link-previews.spec.ts` checks that a ready card and thumbnail stay visible after adding a Markdown label to the same URL and are included at send time.
The unfinished look of a card a send would not carry (dashed outline, loading placeholder, "Not attached yet" / "Preview won’t be sent", dashed strip bar) and the flash when a card turns ready are covered by unit tests in `clients/web/src/components/Composer.link-previews.test.tsx`; no e2e check or recorded scene covers them.
Run the `chromium` and `webkit-iphone` projects for desktop and phone geometry evidence.
The recorded demo remains uncovered because the corpus has no bundled-preview events; image cards do not imply preview authoring, automatic generation, or native sharing support.

`clients/web/e2e/media.spec.ts` checks thumbnail sizing and lightbox activation for full-size images without dimensions, both as an attachment and in formatted text.

Attachment card layout and activation are covered by `clients/web/e2e/attachment-cards.spec.ts` in room and thread timelines on desktop Chromium and iPhone/WebKit.
The checks cover full-width caption geometry, top-right 44-pixel download targets, on-demand preview dialogs, keyboard dismissal/focus restoration, independent caption links/downloads/spoilers, desktop text selection without message actions, and swipe/hold arbitration for file, audio, video, and PDF cards.
Viewer download errors remaining visible on the card after close have component-test coverage; native image/gallery taps with double-tap disabled are covered by `clients/web/e2e/message-gestures.spec.ts` on iPhone/WebKit.
The existing `media` recording still demonstrates image galleries; a recorded audio/text/PDF/video attachment-card scene remains outstanding.

`clients/web/e2e/pdf-preview.spec.ts` verifies PDF page pixels and reopen behavior under the packaged shell CSP, plus the invalid-document fallback (#995).
This automated coverage does not add a recorded scene.

The native iOS text/link/photo Share Extension adds an account/room picker with validated last-destination restore, editable message/card preview, supplied metadata followed by explicit restricted HTTPS preview acquisition, separately confirmed homeserver lookup, Send, and durable draft/unknown-outcome recovery.
The photo increment adds ordered photo thumbnails/filenames, compact multiline-capable captions below each filename, an independent source message, cached previews with retry, top-right trash controls, automatic dismissal after confirmed success, removal before sending, individual and batch size pickers with upload estimates, and per-item partial-delivery recovery.
Photo-specific native/simulator and browser recovery tests complement the signed iPhone/iPad checklist; signed photo acceptance and a native photo recording remain outstanding.
Settings → General → Sharing keeps a recovery link available when the inbox is empty.
Recovery now also has a conditional toolbar entry with a count or read-failure badge and confirmed bulk clearing that fences idle composers and preserves in-flight sends and newly arriving shares.
The native composer omits routine introductory instructions, places an accessible reload icon beside Destination, and shows image removal only for previews that contain an image.
Bulk preview removal appears only for multiple included previews.
Preview descriptions use a multiline editor sized to the available display height.
Link preview controls place the preview action beside the link-only status, with device and homeserver privacy explanations behind adjacent information buttons.
Homeserver preview confirmation is anchored to the corresponding link's button.
It is not covered by the browser demo driver or recorded tours.
Native XCTest and the signed-device checklist in [iOS sharing](ios-sharing.md) cover this separate OS surface; a new native recording remains outstanding.

The native photo composer also provides a master caption, drag ordering, and filenames edited inline with their current values prefilled.
Routine ready labels are hidden; Sending progress and failure/uncertain outcomes remain visible.
These native views remain outside the browser-only recorded tour.
Simulator UI checks exercise inline filename edits, the empty state after removing the final photo, per-photo captions and size selection, and native drag ordering; signed-device photo acceptance remains separate.
