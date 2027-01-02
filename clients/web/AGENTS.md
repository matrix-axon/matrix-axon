# clients/web — agent & developer notes

Preact + TypeScript + Vite SPA (ADR 0046). Setup, scripts, and env vars are
in [README.md](README.md); this file is the working knowledge that isn't
obvious from the code. The governing design is
`docs/adr/0046-web-client-framework-and-roadmap.md` — read its roadmap table
before starting a milestone.

## Ground rules

- **One silo per PR** (project-wide rule): a web PR touches only this
  package (plus its CI workflow). Server changes — even one-line ones this
  client needs — are separate PRs on separate bookmarks.
- **The OpenAPI contract is the boundary.** `src/api/schema.d.ts` is
  generated (`pnpm gen:api`) and committed; CI fails if it drifts from
  `openapi/openapi.json`. Never hand-edit it; never widen a type to work
  around the contract — if the server lacks a field, model the gap
  explicitly (see the `sync_state` note below).
- **TUI parity is the spec for shared semantics.** Room-list
  sort/filter/titles (`src/stores/room-list.ts`) are ported from
  `clients/tui/src/app/rooms.rs`; the HTML subset mirrors
  `clients/tui/src/html.rs`. When behavior is ambiguous, read the TUI
  source and match it — and leave a comment pointing at the Rust original.
  Web intentionally uses Favs as an independent favorites-first toggle rather than a favorites-only category.
  Ctrl+Alt+F (Command+Option+F on macOS) toggles it, leaving the category and name filters alone.
  Sort, category, Favs, sorting favorites by recent activity, name query, and account narrowing persist in the local settings envelope.
  `spaces.accountFilter` shares `settings.roomAccountFilter`; `effectiveAccountFilter` falls back to All while account availability is unknown or the saved account is unavailable, without erasing the saved choice.
  Settings writes merge only fields changed in this tab into the latest local envelope.
  Loading settings is read-only; defaults and migrations normalize on the next preference write.
  Name queries save after a short debounce and flush on blur, page hide, visibility changes, and App cleanup.
- **Live testing:** message sends and other mutations against the live
  server go to the "Axon Testing" room only
  (`!SScJmZuEkBUnuydXdf:bostoncoop.net`). Everything else is a real account.
  Reads are safe anywhere. Mint tokens with `axon token issue`, revoke when
  done.

## Architecture

- **Service graph** (`src/services.ts`): auth provider → typed API client →
  stores, built once in `createServices()`, provided via context
  (`useServices()`). Tests build the same graph over msw + in-memory
  storage via `src/test/services.ts` — components never construct services.
- **Image pack rooms are hidden** (ADR 0156 § 2, `isPackRoom`).
  `rooms.listedRooms` leaves them out: read it for anything that offers rooms to choose from.
  `rooms.rooms` has every joined room, for looking one up: a pack room opened from a link still needs its title.
  The rooms store gives a pack room no unread counts, so no total has to filter.
  Unread threads are different: `threadUnread.entries` keeps a pack room's, because the open room holds its read receipt back for them, and `listedEntries` and `count` leave them out.
  The iOS share extension filters its own list, in `TextShare.swift`.
- **Anything that holds an account's image packs** drops them when `imagePacks.revision(accountId)` changes (ADR 0156 § 4).
  `stores/image-packs.ts` counts the frames that can change them and reconnects, for accounts that are not on screen too.
  Do not match those frames anywhere else, and key the cache of issue #825 on the same number.
- **A new Settings page** needs its id in `settings-paths.ts` and its own `<Route>` in `app.tsx`; without the second it is "Not found".
- **Space visibility** comes from `spaces.visible`, independent of room filters and sort.
  The picker uses the joined graph and cached browse memberships, scoped to the account.
  Keep joined branches, including parents whose only children are subspaces.
  Expansion preferences survive sign-out and cache restore.
  Prune paths only against confirmed joined rooms.
  Hide only isolated spaces with confirmed empty membership, and keep unknown or failed roots available.
  Refresh both account reads on reconnect and on graph invalidation.
  Browse invalidations refresh cached browse memberships.
  Cached browse memberships expire locally, and the picker never requests homeserver discovery.
  The legacy children read supplies the shallow picker on servers without the graph route.
  Room Information and the Spaces picker start a nested crawl only on explicit browse for a joined root.
  The picker opens its browser on touch and hold or through the space context menu.
  Touch and hold yields to reordering while **Reorder spaces** is active.
  The space rail and the room list share `components/ContextMenu.tsx` and `components/use-touch-hold.ts`.
  A menu that a hold opens sits under a finger that is still down: it takes no focus, and it ignores any click that did not begin with a press inside it, because Android's WebView and iOS Safari hit-test the release's click against the page as it is then.
  Never put `-webkit-touch-callout: none` or `user-select: none` on a row in reorder mode: iOS then starts no drag at all.
  The open browse replays loaded pages from page one on matching browse and graph invalidations and on reconnect.
  Expiry removes cached paths locally, and a server without the nested browse route keeps the direct-child view.
  The rail dialog refreshes direct children on root link changes, hierarchy invalidation, and reconnect, through local reads up to the hierarchy page limit.
- **Room Information members** use `/members/page` (ADR 0137) with server search, snapshot coverage, and resolved power levels.
  **Show all** reads the current query in batches of 500 and **Stop loading** keeps the pages already loaded.
  Long rosters window their rows inside the panel's scrollport.
  The panel replays its loaded pages on a matching `members` frame, on reconnect, and after invite and cancel-invite.
  Closing the panel releases the list and reopening it starts at page one.
  Selecting a roster identity opens User Information in the same pane, where the user can choose **Direct message** or **Verify**.
  Close and Escape from a roster profile return focus to the room title, which opens Room Information.
  Only a roster profile offers **Back**, which reopens Room Information from page one.
  Android's Back button does the same, and closes a profile opened from anywhere else.
  The `/members` projection supplies display names and mentions.
  Opening a room and manually refreshing its member list both update that projection.
- **State is @preact/signals** in plain store factories
  (`src/stores/*.ts`), unit-testable without rendering. Direct
  `signal.value = x` writes are the idiom; the `react-hooks/immutability`
  lint rule is disabled for exactly this reason.
- **Auth seam** (`src/auth/provider.ts`, per ADR 0031): `getToken()` (sync
  or async), `onAuthFailure()`, `LoginBootstrap` UI slot. Token-paste over
  `localStorage` is the alpha implementation; OAuth/PKCE and a Tauri
  keychain provider must fit this interface without consumer changes.
- **Settings** (`src/stores/settings.ts`): one schema-versioned
  `localStorage` envelope. Add fields with defaults (old envelopes must
  parse); bump the version only for incompatible reshapes. Anything
  unparseable resets to defaults.
- **Timelines** (`src/stores/timeline.ts`): server pages newest-first;
  stores hold ascending display order. One factory serves both the room
  timeline and thread timelines (`threadRoot` param). Sends render an
  optimistic local echo (`TimelineEvent.localEcho`, a client-only extension
  of `EventDto` — not server-driven, same pattern as `sync_state` below) with
  a synthetic `local:<uuid>` event id, then reconcile by re-fetching the
  confirmed event and patching it in place, or marking the echo `failed`
  (retryable via `retrySend`/discardable via `discardSend`) on a definite error;
  edit/redact/react use the same re-fetch-and-patch shape against a real
  event id (scroll position survives throughout — no full reload).
  A `5xx`, a timeout or a lost connection does not say whether the message was sent (issue #1379), so that echo is `unknown`, not `failed`, for `UNKNOWN_SEND_GRACE_MS`.
  Its event settles it whenever it arrives, even after it reads as failed or was retried (`mayHaveSent`); `confirmedEchoIndex` is the one matching rule, and gives a pending send first claim.
  An event settles one send at most (`claimedEvents`), and the event ID in the server's answer outranks any match on content.
  So a content match for a pending send is a guess (`EventGuess`): if the answer names another event, or refuses the send, the echo comes back and the event goes to the send it does match.
  Never put an unknown outcome in `error`: the banner would outlive the event that settles it.
  The room timeline requests portal history placement and uses the returned setup boundary for live inserts.
  Forward paging in a portal anchors on the last confirmed event ID because imported timestamps can precede room creation.
- **Staged attachments outlive the room switch too**
  (`src/media/attachment-staging.ts`, issue #89): staging is retained per scope
  (`accountId\0roomId`, plus the thread root in `ThreadPanel`) with an LRU cap of
  3 — real file bytes, unlike the ~1 KB events the timeline cache holds. Three
  rules, each of which a plausible refactor undoes:
  - **It lives in the service graph, never in the component.** `RoomPage`
    unmounts whenever the route leaves a room, and on a phone that is _every_
    room change (back to `/`, then into the next room). A first version kept the
    buckets in `useAttachments`; it passed every desktop test, survived
    room-to-room switching, and did nothing at all on a phone.
  - The active batch is resolved **during render** from `scope`, never swapped in
    by an effect — an effect runs after the new room paints, leaving one frame in
    which the composer shows, and `Enter` sends, the previous room's files.
  - `shrink()`'s downscale resolves its item **by id across every scope**,
    because a decode outlives the room it started in; resolving against the
    active scope drops the result and leaks the full-size object url.

  Unmount is therefore _not_ a release point. The release paths are remove,
  send, LRU eviction, and `clearAll()` on sign-out
  (`connectAttachmentReset`).

- **Timeline stores outlive their mount** (`src/stores/timeline-cache.ts`, ADR
  0085 phase 1): `RoomPage` acquires from an account+room-keyed LRU instead of
  building a store per mount, so a room re-entered in one session paints its
  events at once and reconciles through `loadLatest()` — which over a populated
  slice _is_ `refreshHead`'s gap-fill merge. Two rules the cache exists to
  respect: a store holding a local echo is **never** evicted (eviction would
  destroy an unsent message and leak its preview url), and a slice parked in
  history (`!atEnd`) is **not** reused, because `refreshHead` deliberately
  refuses to move one, so re-entry would show history with nothing since. Those
  two rules collide when a parked store holds an echo — keep the store,
  `resumeAtHead()` the slice: the parked history and cursor go, the echo stays,
  and the head load lands on the newest page. `refreshHead`'s disjoint-replace
  branch keeps pending echoes for the same reason (an unsent send is not
  history, and no server page can speak to it). The
  whole cache is wiped on sign-out (`connectTimelineCacheReset`) — the service
  graph outlives the session and nothing reloads the document.
- **Uploads go through `Platform.upload`, never `fetch`** (ADR 0150).
  It is the only call that reports progress: `XMLHttpRequest` in a browser (`platform/xhr-upload.ts`), accepted chunks in the shell (`shellUpload`, `platform/shell-http.ts`).
  It has no total deadline.
  `withUploadWatchdog` (`platform/upload-watchdog.ts`) ends one that stops moving for 75 s, or goes unanswered for 180 s after its last byte, and rejects with a `TimeoutError`, which `media.upload` reports as `stalled`.
  The shell rejects the same way when its plugin finds the connection dead first, after 30 to 40 s.
  The raw transports are not exported, because the shell's plugin has no timer of its own: a new platform, or a test's fake, wraps its transport in the watchdog too.
  The echo's percentage lives in `TimelineStore.uploadProgress`, beside `events`, so that a percent does not render every row.
  msw reports a whole body as one progress event: test progress with a fake transport, or in `e2e/media-send.spec.ts`, where `/__e2e/upload-hold` stops the mock reading partway.
- **Durable content cache** (`src/stores/cache-store.ts`, ADR 0085 phase 2):
  IndexedDB behind a `CacheStore` port, with an in-memory adapter for tests —
  no `fake-indexeddb` anywhere. **Every operation is best-effort**: a refused
  open, a quota rejection, or a malformed record resolves to "no cache" and
  never rejects into a caller. Records are keyed by
  `(apiBaseUrl, token fingerprint)`, _not_ by account id — `GET /v1/rooms` is
  cross-account, and the token is what identifies the reader; a token swapped
  without a sign-out therefore misses the cache instead of showing the previous
  reader's rooms. What reaches disk is an explicit **allow-list projection**
  (`room-list-cache.ts`), so a future DTO field cannot carry message text onto
  disk ahead of phase 3's opt-in; the room-list _preview_ is message body text
  and is deliberately not cached. Two rules with teeth: the whole cache is
  wiped on any sign-out and whenever the setting is turned off, and a restore
  must never land on top of a settled refresh (`hydrate`'s guard). Any "load it
  if nobody else has" call site goes through `rooms.ensureLoaded()` — a restore
  makes both `loading` and `rooms.length` say "loaded" while the rows are still
  unconfirmed, which silently turned four guards into "never refresh" (#101).
  The corollary is stronger than it looks: cached content is fine to _render_,
  but a **mutation computed from a list must not run off an unconfirmed copy of
  it** — a stale render is corrected by the next refresh, a stale bulk write is
  not (#102). One record per reader is enforced by pruning every foreign key
  in the `rooms` area on each successful write, which assumes **one token per
  origin** — true while the token lives in `localStorage`. Per-tab tokens
  would make two tabs delete each other's record on every write, so neither
  reader ever gets a hit and the cache degrades to "off" without erroring.

  The room list keeps a **second record**, the server's list as of its cursor
  (ADR 0134, `readServerView`/`writeServerView` in `room-list-cache.ts`), in the
  `meta` area so the painted record's prune leaves it alone. Every refresh sends
  that cursor as `since` and merges the delta into this record, never into the
  painted rows, and the merged list then goes through the ordinary refresh path
  as though it were a full response. So the record must only ever hold what a
  response said: the painted rows carry live patches (one of them in place, in
  `noteActivityRoom`), which is why `doRefresh` hands the pipeline copies. A
  merged list whose length is not the response's `total`, or a `400` to a
  cursor, drops the record and reads in full once. The restore of this record
  is off the critical path in two ways: a refresh waits on it for at most
  `SERVER_VIEW_RESTORE_DEADLINE_MS` and then reads in full, and a restore that
  found nothing is retried by the next refresh rather than memoised. Reads,
  writes and drops of the record all run through one queue in the cache module,
  because the "already saved" mark that lets an unchanged delta skip its write
  is only true in the order those operations happened.

  Two rules the cache needs that a wipe alone cannot give it, both found in
  review:

  1. **A response belongs to the session that asked for it.** A `/v1/rooms`
     request issued under one token can complete after a sign-out and the next
     paste; applying it then writes the previous reader's rooms under the new
     reader's cache key, which lands _after_ the sign-out wipe and so survives
     it. `resetSession()` bumps a generation, and completions that do not match
     are discarded — the WCR-03 request-generation guard applied to identity
     rather than ordering. It binds the **cache read** as well as the network
     one: a sign-out leaves precisely the pristine store (no rows, unsettled)
     that `hydrate()`'s freshness guard treats as safe to write into, so
     without the generation check a boot read still in flight would repaint
     the just-cleared list with the previous reader's rows.
  2. **A wipe is a barrier, not an event.** `clear()` bumps `CacheStore.generation`
     **synchronously**, and writers capture it before their first await and
     re-check before committing. Otherwise a write already in flight lands on
     top of the wipe that a sign-out or a disabled setting just requested, and
     "turning this off erases what was stored" is not true.

- **Sanitizer** (`src/html/sanitize.ts`): DOMPurify + Matrix subset +
  transforms (data-mx-color/bg → inline style, spoilers → click-to-reveal,
  legacy `font color`, mx-reply dropped with contents, bare-URL
  linkification skipping a/code/pre). Gotcha: custom attributes whose
  values look like URI schemes need `ADD_URI_SAFE_ATTR` or DOMPurify drops
  them. `<img>` is admitted for `mxc://` only (M-W8, ADR 0064): the
  `uponSanitizeElement` hook copies a safe `mxc://` src to `data-mxc` and
  always drops `src`, so a remote `http(s)` src (a tracking pixel we cannot
  proxy) never survives; `FormattedBody` resolves `data-mxc` after mount.
- **Timeline scrolling** (`RoomPage`, ADR 0076): the scroller is anchored by
  hand (`overflow-anchor: none`) — a held row plus the scroll offset it was
  measured at, so the measurement survives the reader's own scrolling. Do not
  re-capture the anchor per scroll event: reading geometry forces the layout
  that renders incoming rows, so the capture triggers the growth it means to
  measure. `.event-row` deliberately carries **no** `content-visibility`; its
  size guesses were the shifts. Windowing (#26) is the way back to a bounded
  row count.
- **Media** (`src/media/`, ADR 0064): a browser cannot put a bearer token on
  `<img src>`, so `MediaService` fetches every `mxc://` through the proxy and
  hands the DOM a blob URL. The cache **refcounts** — the timeline is not
  windowed, so a size-based LRU would revoke a URL a mounted `<img>` still
  points at; `acquire()` returns a handle whose `release()` the caller must
  call, and only zero-ref entries are eligible for the 32-entry LRU. Lazy-load
  via one shared `IntersectionObserver` (`useMediaBlob`), which falls back to
  eager acquire under jsdom. A decode failure surfaces only at `<img>`, via
  `onError` — but so does a perfectly
  good image WebKit fumbled, which on iOS is the commoner cause, so the first
  `onError` re-fetches under a bumped `attempt` (a cache-key component, giving
  a fresh blob URL) and only the second paints a placeholder, which always
  offers Retry — as does a failed _fetch_, or one decode glitch plus one
  network glitch rebuilds the dead end. **Never report a decode failure as a
  decryption failure** (#359): the client cannot tell ciphertext from a format
  its sniffer lacks, so no message claims one. `MediaService` sniffs each
  object's head (`sniff.ts`) and `imageDecodeFailureMessage` prefers that over
  the sender's declared type, falling back to it for bytes nothing identifies.
  A decode verdict is keyed to the object url it was reached on: `useMediaBlob`
  holds its previous `ready` state until an after-paint effect, so a retry that
  cleared the failure on the click would re-mount the failed url and relatch.
  **The proxy does not hand back ciphertext.** It answers 404 while an event is
  undecrypted, and once decrypted the AES key is inside `content.file.key`, so
  a decryption failure is a `422 media_undecryptable` — not a 200 of noise.
  That code is the _only_ basis on which this client says the words "could not
  decrypt", and it suppresses Retry, because the same ciphertext would come
  back and fail identically (#361). ADR 0064/0101 assumed
  otherwise; the gates built on that assumption (withholding Download for
  unidentifiable bytes) have been removed, so any bytes that arrive are
  offered for Download.
- **Timeline media visibility** (`AppServices.timelineMediaExpanded`): an in-memory signal, shared by rooms and threads, starts expanded on each app load.
  `/collapse` and `/expand`, plus Ctrl+Alt+C/E (Command+Option+C/E on macOS), set it explicitly rather than toggling it.
  Collapsed messages retain captions, filenames, links, and downloads; avatars and inline custom emoji stay visible.
  `EventBody` controls ordinary media and URL cards; `MediaGalleryRow` swaps its grid for compact attachment metadata while retaining the outer row for scroll anchoring.
  Non-emoji images in formatted text and collapsed captions become alt text before media acquisition.
  Keep composer previews independent of this timeline-only choice.
  Collapsed gallery event IDs and highlight styling belong to the inner attachment items; shared captions remain deduplicated.
  Collapsed media reply quotes render text excerpts because their jump overlay covers embedded attachment controls.
  While timeline media is hidden, grouped galleries intentionally offer metadata and downloads; use Ungroup images for each message's reply/react controls and configured row gestures without showing the images.
  Image viewing and gallery-grid keyboard/gesture interactions return with `/expand`.
- **Command+Option shortcuts** (`shortcuts.ts`): use `event.key` when it reports a plain Latin letter or bracket, with a `keyCode` fallback for the bound keys whose reported character can be composed by Option.
  Avoid matching `event.code` for these shortcuts because it identifies the physical key. For example, `KeyF` types `u` on Dvorak.
  Unshifted mappings cover C, E, F, M, S, and the brackets. Shifted mappings cover R for reordering favorites and S for reordering spaces.
  Safari handles Command+Option+R as reload before the page receives a keydown. Use Command+Option+Shift+S for reordering spaces on Apple platforms and Ctrl+Alt+R elsewhere.
  AltGraph can present as Ctrl+Alt on international keyboards.
  `useShortcuts` leaves AltGraph and active IME composition to text entry for every Control+Alt or Command+Option chord, including the room-step arrows.
  The shared guard also recognizes IME keydowns reported as `keyCode === 229`.
  Safari 18.5 and Chrome 158 on macOS 15.5 reported 67, 69, or 70 for C, E, or F across U.S., Dvorak, Russian, Greek, and Dvorak - QWERTY ⌘ layouts.
  Their reported characters included `ç`, `ƒ`, `´`, `Ρ`, `Ϊ`, `Dead`, and plain letters.
  An earlier U.S. layout probe in Safari 27.2 on macOS 26.7.3 recorded `ç`/`KeyC` and `´`/`KeyE`. Follow-up for C, E, and F on current Safari and the native shell is tracked in #1303.
  Safari 27.2 and a clean Chrome 158 profile on macOS 26.7.3 ran the spaces, reorder, and direct message chords with both U.S. and Dvorak layouts.
  Other Latin layouts for those chords are tracked in #1322.
  Safari delivers Command+Option+M to the page before the Minimize All menu action. Axon cancels the keydown when it opens the direct message form.
  Dvorak reported 219 and 221 for the brackets with physical codes `Minus` and `Equal`.
  The physical bracket keys reported 191 for `÷` and 187 for `≠` under Dvorak.
- **Attachment cards** (`components/MediaAttachment.tsx`, `MediaTile.tsx`): captions span the card width and the shared `MediaDownloadButton` occupies the top-right header/tile corner.
  `openMediaCard` delegates clicks once from `data-media-preview-card`, excluding nested controls except the real filename/tile opener.
  The message touch recognizer resolves the card to that opener, preserving configured double-tap, hold, and swipe actions while leaving nested links and download controls independent.
  `openMediaCard` ignores modifier clicks and selections touching the card and focuses the real filename/tile button before opening, so dialog dismissal restores a useful target.
  Every supported attachment kind opens in the existing `Lightbox`; text remains escaped/highlighted, and the existing type/size eligibility and on-demand loading rules apply.
  Text preview clicks/selection are exempt from backdrop dismissal.
  Download errors persist on the card after viewer close; a fresh viewer or download attempt clears the previous error.
  Unsupported and oversized files have no preview control and retain their download icon.
- **Custom reaction images** (`components/ReactionContent.tsx`): valid MXC reaction keys render through the existing authenticated media service in room and thread chips.
  The fixed 20px slot lazy-loads a 32px thumbnail and tries the original once on a fetch or decode failure, then retains a placeholder.
  Account and MXC changes remount the image child so async state cannot cross identities.
  Counts, sender tooltips, and toggle requests retain the existing reaction aggregate and original key; live updates and reconnect reconciliation remain owned by the timeline store.
  The optional aggregate `shortcode` supplies a validated display label; older servers, cached rows, and invalid or absent labels retain “Custom reaction”.
  Render supplied shortcodes as plain text only.
  Remove the temporary `ReactionTally` compatibility extension once the generated API schema includes `shortcode`; until then it allows this client change to land independently of the server change.
  Each message owns one active reaction tooltip so a focused chip yields to a hovered sibling.
  Existing media performance marks cover these requests; no additional debug setting is needed.
- **Markdown-on-send** (`src/markdown/markdown.ts`): plain prose sends a
  bare body; detected formatting sends `org.matrix.custom.html`. The server
  never interprets Markdown. Raw inline HTML in composer input is escaped.
  Single line breaks in formatted prose render as `<br>`.
  A bare URL can trigger Markdown formatting.
- **Inline composer emoji** (`src/inline-emoji.ts`, `components/EmojiPicker.tsx`): the full picker is shared by reactions and composers.
  Standard shortcode completion and typing a recognized closing colon insert Unicode through the native editing helper; skip active IME, paste, escaped tokens, and slash commands.
  Typing a standard name chooses Unicode; custom suggestions and picker entries retain their selected image even when names collide.
  An immediate plain Backspace after typed-colon conversion restores an escaped shortcode through the native insertion helper, so it stays literal on send.
  Keep this transient restoration scoped to the exact draft and collapsed caret; input, navigation, selection, blur, hydration, and scope changes clear it, and undo/redo must not re-arm it.
  Composer insertion uses the native textarea editing helper and saves bounded UTF-16 ranges with the chosen MXC and shortcode.
  Room draft values retain their interoperable `text` field and optionally carry `inline_emoji` bindings in the same atomic device-state value.
  Bindings must validate against the exact text and remain scoped to the composer/account/room.
  Use the native `beforeinput` range when rebasing repeated names; common-prefix/suffix inference alone cannot distinguish edits among identical tokens.
  Formatting preserves bindings, edits inside a token discard them, and undo/redo restores bounded snapshots (128 entries and at most 1 MiB of retained text, excluding the current entry).
  Keep a running history length; an untracked native history state starts a new plain-text history origin rather than restoring orphaned image identities.
  Scope changes re-seed text and bindings together; failed-edit drafts store an explicit binding array, including an empty one.
  Sending protects custom tokens from Unicode expansion/Markdown, generates MXC `img data-mx-emoticon` tags only in eligible text nodes, and retains readable fallback text.
  Outgoing sanitization uses a separate DOMPurify instance so display-only MXC-to-blob rewrites never reach the wire.
  Markdown sanitization strips source MXCs before binding rendering; only generated emoji image sources receive the final sanitizer exception, never links.
  Sender-provided titles are not display-allowlisted; outgoing titles and sources are restricted to generated emoticon images.
  Construct image nodes and fragments in the inert template document to avoid native MXC loads.
  Edit recovery excludes rich-reply fallback subtrees.
  Completion discovery retains at most two usage snapshots for thirty seconds within a mounted account/room scope; picker refresh and explicit sends stay fresh.
  Emoji ownership follows the account/room/API independently of optional sticker sending, and the existing control opens insertion directly while editing.
  Captions and failed-media retries retain their formatted body; scope changes invalidate picker callbacks and transient history.
- **Bundled URL previews** (`src/link-previews.ts`, `components/LinkPreviews.tsx`): `EventBody` appends image/text cards for room and thread messages, including media captions.
  Compact pinned thread-root headers disable the cards through `EventBody`'s `showLinkPreviews` prop; full message rows retain them.
  The standard `m.url_previews` field takes precedence over `com.beeper.linkpreviews`, including empty arrays and malformed values.
  Cards derive from current event content, so the existing edit/redaction/reconnect reconciliation updates them without a separate store.
  Parsing and output are bounded; matched HTTP(S) URLs must occur in the body, and credentials in destinations are rejected.
  `LinkPreview` is the shared validated shape and `LinkPreviewCard` consumes it; pending-share UI must reuse them rather than parse metadata again, and the composer's cards reuse `LinkPreviewText`.
  Metadata is rendered as text; eligible PNG/JPEG/WebP MXCs resolve lazily through `useMediaBlob`, with a fixed image slot and a 2 MiB streamed response ceiling.
  Plain images request 480×270 thumbnails and can fall back to the original; encrypted descriptors go directly through the authenticated decryption proxy, never homeserver thumbnailing.
  Missing/invalid images retain the text card; decode recovery is bounded and media handles release on replacement, unmount, or late completion.
  Image children remount on account/object/session changes; the opaque auth session ID stays stable across OAuth token renewal.
  Media cache hits do not consult authentication; actual session changes clear cached/in-flight entries and fence late results, while Matrix account IDs partition the cache.
  Network/auth image failures retain an explicit retry outside the card link and retry after reconnect; permanent format/decryption/size failures retain text fallback.
  Plain source metadata may exceed the original-image budget because rendering requests bounded server thumbnails; encrypted originals retain dimension/byte limits.
  No webpage or external image URL is fetched and no preview is generated by rendering.
  Formatted messages containing spoilers suppress all cards to prevent metadata from revealing hidden content.
- **Composer link previews** (ADR 0132; `src/composer-link-previews.ts`, `src/link-preview-send.ts`, `src/preview-links.ts`, `components/ComposerLinkPreviews.tsx`): the room and thread composers author `url_previews`.
  `preview-links.ts` is the one static eligibility check and link identity (`new URL(link).href`), shared with share recovery; the native readers and the server read the same fixtures (`incoming-share/fixtures/device-preview-urls.json`, `fixtures/link-identity.json`).
  One controller per `Composer` mount holds one draft's cards.
  It is created with the draft it starts from, and `reset` adopts a restored or pushed draft, whose links are never looked up until retyped; `take` hands the send its kept cards and starts the next draft.
  A link holds a card slot only once whitespace follows it, or once it was pasted or dropped (`inputType` `insertFrom…`), so partial links typed on the way are never fetched.
  The homeserver is asked from a card's button, or on its own under `homeserver-auto`; `automaticSource()` picks the source a new card asks without a tap, and `null` leaves the card at `offer`.
  The result cache (20 links) lives in the service graph and is wiped on sign-out; a lookup stores through `cache.writer()`, taken when it starts, so a result in flight across the wipe is dropped rather than carried into the next session.
  Suspension (a staged attachment, a slash command) is applied from the new text inside `change()`, before `previews.edit`, so a pasted `/spoiler <link>` never starts a lookup.
  `planLinkPreviews` decides the field against the _formatted_ body the server matches: off or an edit omits it, kept cards are sent after `previewPreflight` degradation, any other eligible link sends `[]`.
  The exception is an ask-first draft (`PreviewDraft.askFirst`: previews on and no automatic source, the browser's default): `[]` is sent only when the user asked the homeserver about (`asked`) or discarded an eligible link in the body, and otherwise the field is omitted; `planEditPreviews` applies the same test to added links (ADR 0132 § 6, as amended).
  A failed edit's reopen carries `asked` in `EditPreviewsState`/`EditPreviewSeed` alongside `discarded`; a restored draft starts with neither (#1544).
  "Off" includes a stored `device` with no device source; `linkPreviewsEnabled` is the one predicate, and `useMessageComposer` passes no `linkPreviews` to the composer then, which is what keeps the field out.
  A message holding a discarded link waits for `markerFits` before the draft clears, because only then could omitting the field expose that link.
  Thumbnails travel as bytes in `SendOptions.linkPreviews` and are uploaded on every attempt; never cache or retain an `image_upload_id`.
  A rejection in ADR 0132 § 6's table sets `localEcho.previewsRejected`, and Retry then sends `[]`.
  A `/send` carrying `url_previews` gets `AXON_PREVIEW_SEND_MS` (the client reads the body), because axon runs it under its upload timeout.
  jsdom sends a `File` body as the text "undefined": assert upload bytes on the `File` handed to `media.upload`, not on the wire.
- **Link schemes are matched in any case and sent lowercase** (`html/linkify.ts`): `matchUrls` accepts `Http://` and `HTTPS://` (a keyboard capitalizes a message's first word), and the composer rewrites each bare link's scheme to lowercase outside code before sending (`lowercaseLinkSchemes`, code from `markdownCodeRanges`), keeping the length so inline-emoji offsets hold.
  The server matches a preview's `matched_url` against lowercase schemes only, so the checks that mirror it use `serverBodyUrls`, and `isPreviewLink` requires `https://` as written; the card controller scans the lowercased form, so a card's `matched_url` is what the server will find.
  `matrix:` stays lowercase-only.
- **Routing**: history mode (signed off). The deep-link contract is
  `/:accountId/rooms/:roomId` + `?thread=<root_id>` + `?event=<event_id>` —
  search (M-W10) and the mobile clients build on it; do not change it.
  Deployment requires unknown-path → `index.html` rewrite.
- **The client may live under a path** (ADR 0144, `src/app-base.ts`). The
  deep-link contract above is in _app paths_, which are base-less; URLs carry
  the base. Every in-app link is `href={appUrl(path)}`, every navigation is
  `route(path)` or `navigate(path)` with an app path, and the current location
  is read with `appPathOf(location.href)` or `useLocation().path`, never
  `.pathname`. Helpers that build destinations are named `…Path` and return
  app paths. Browser storage goes through `appLocalStorage()`,
  `appSessionStorage()` and `appIndexedDb()`, which add the `@/axon` suffix
  under a base and nothing at `/`. The `no-restricted-syntax`,
  `no-restricted-globals` and `no-restricted-properties` rules in
  `eslint.config.js` enforce all of this outside `app-base.ts`. A lint pass
  is not proof, because a computed `href` can still skip `appUrl`: a change
  to navigation adds a case to `e2e/base-path.spec.ts` and runs
  `pnpm test:e2e:prefixed`. The bundle's one `<base href="/">` in
  `index.html` is the relocation marker; the build fails without exactly one.
- **Marking a room read** (ADR 0096).
  `RoomPage` has three effects that clear the unread badge, advance a marker from the room summary, or advance a marker and receipt from the timeline.
  All three require the timeline to finish loading and `showingNewestEvents` to be true.
  `showingNewestEvents` requires both `unanchored` and `timeline.atEnd`.
  A jump to date parks the slice in history without adding an anchor to the URL, so the badge stays unread when focus returns to that view.
  A view anchored in history can already have the newest events loaded, so it must catch up past its anchor before it may claim them.
  `ThreadPanel` uses `showingNewestReplies` for the corresponding checks on its own timeline before advancing its marker, clearing its badge, or sending a receipt.

  The four effects also call `readActivity.canAutoRead()` immediately before claiming.
  It checks current focus, visibility, and the five-minute idle window.
  `connectLiveThreadUnread` suppresses the badge for the open thread only while that same check passes.
  The `resumes` signal rechecks open views on foreground return within the idle window or on a new interaction.
  The shell records a notification tap as activity even if it arrives before the window regains focus.
  A tap still needs the foreground and timeline checks.

  Removing any of these gates makes the client claim messages as read that it
  never displayed: the badge vanishes for the session and returns on reload
  (`POST …/read` is a verbatim pass-through — the receipt lands, naming an event
  that does not cover the unread tail, and the server-derived count is
  recomputed from it, ADR 0089), and the marker is cross-device, so
  `connectReadMarkers` zeroes the badge on your _other_ devices too.

  **The only release for an anchored view is `anchorCaughtUp`** (`timeline/newest-seen.ts`, shared by the room stream and the thread panel).
  The slice must be at the live end and the view must show the bottom edge of the newest rendered row (`.timeline-newest-seen`) after revealing the anchor, for the current scope, anchor, and newest event ID.
  This lets a notification tap (`notificationPath` uses `?event=` and adds `?thread=` for a reply) mark the room or thread read without a room switch.
  Scrolling down from a search hit can satisfy the same check.
  Keep the newest-row visibility check even when `atEnd` is true.
  Two corollaries follow from this rule.

  - An `?event=` naming a reply in the **open thread** is the panel's anchor,
    not the stream's (`streamAnchor`): the stream cannot render it, loads the
    live end as for a plain `?thread=`, and must not jump toward the reply.
    Treating it as the stream's anchor kept the room gate — and so the receipt
    the panel names through `mayNameRoomReceipt` — shut for the visit.
  - An anchor the server cannot resolve **must be dropped from the URL**
    (`dropUnsatisfiableAnchor`), because a lingering dead `?event=` leaves every
    one of these gates closed for the room's whole visit while the user reads
    the newest messages.

- **Which event is named** is a separate question from the gates above, and the
  timeline effect answers it twice from one candidate set (ADR 0089). The
  cross-device marker is a display-order artifact and names the **display-last**
  event on `origin_ts`; a Matrix receipt is interpreted in **arrival** order and
  names the greatest **`arrival_order`**, which is also the key
  `ephemeral-sender`'s forward-only floor runs on. **Do not collapse these into
  one pick.** They disagree whenever a homeserver delivers an event stamped
  earlier than events already held — routinely, for a bridge backfilling a
  conversation into a freshly created portal, where the room's only message is
  oldest by `origin_ts` and newest by arrival order. Naming the display-last
  event there receipts a portal state event that does not cover the message, so
  the room shows unread forever; and handing the arrival-newest event to
  `advanceReadMarker` instead would feed it an older `origin_ts` than it already
  holds, so the marker — forward-only on `origin_ts` — would simply stop
  advancing. Local echoes carry `arrival_order: -1` and are excluded by their
  `local:` id prefix; display _ordering_ stays on `origin_ts` (#133).
  **The candidate set is what actually rendered** — it runs through
  `isVisibleTimelineEvent`, the same predicate that builds `visible`. ADR 0089's
  contract is "among the events it has actually displayed", and under the default
  `stateEvents: 'important'` the events that predicate hides include the very
  `uk.half-shot.bridge` event from the bug report. Both picks read this set, so
  an unfiltered one lets an unrendered event become the receipt target _and_ the
  position of the "new messages" line. Caught in review on #165 — the first
  version filtered only local echoes and the thread cutoff.
- **Show polls only from the server's `poll` object** (`src/polls.ts`, `src/stores/polls.ts`, ADR 0155).
  Never read a poll event's own `content` or, for an end, its `body`: anyone can send an end that says anything.
  `closedPoll` decides whether an end is shown, and `pollText` words every one-line surface.
  A poll not sent yet lives in `src/stores/new-polls.ts`, not in its dialog, so that a failed send, a closed dialog or a room change keeps what was typed.
  A retry of the same poll keeps its `txn_id`; a changed one gets a new one, because the server refuses a known transaction with other content.
  Live frames never carry `poll`, so a new view that keeps a poll event outside a timeline store must `polls.attach` itself as a holder.
- **Mark rooms read unopened only through `markRead.markRoomsRead`** (`src/stores/mark-read.ts`, ADR 0153).
  Zeroing the counts and writing `read_markers` without the receipt looks right until the next room-list read (#105).
  It writes markers only for rooms the server marked, and puts a failed room's badge back unless the server has reported a newer count.
  A room is unread to it by its counts _or_ by a listed unread thread, since the counts can be zero while a thread is unread (#1671).
  A receipt cannot be taken back, so callers ask first with `MarkRoomsReadDialog`, and only once `rooms.confirmed`.
  The one exception is the room list's button after the user has turned the question off (`settings.confirmMarkShownRead`); "Mark all as read" in Settings always asks.
- **A room row, the Unread filter and the button that marks the shown rooms read must pick the same rooms** (ADR 0153, #1766).
  A row is unread by its counts or by a listed unread thread (`threadUnread.roomKeys`); the second has the activity dot, never a number.
- **The room-list badge and the Threads badge must agree.**
  The optimistic clear on room entry waits until every thread in the room is known read.
  Opening a room does not read its threads, and clearing early left a room with no badge in the list _and_ an unread count on the Threads button — two indicators disagreeing about the same room.
  It re-fires when the last unread thread is opened.
  The room list clears the badge sooner, as the room is opened, so it goes through `clearBadgeOnOpen`, which leaves a room with a listed unread thread alone (#1671).
  The settledness rule is the same as everywhere else here: unfetched summaries or an unhydrated marker namespace mean "not known yet", so the clear waits rather than assuming the room is clean.
  The one exception is a summary fetch that _failed_ — waiting on success froze a room's badge for good after a single transient 5xx, so an error falls back to clearing.
- **`no-console` is on for `src/`, allowing only `info`/`warn`/`error`.**
  A debug `console.log` shipped to production from inside a hot memo, stringifying a room's whole timeline slice on every recompute — caught in review, by no gate.
  Tests, e2e specs and scripts are exempt.
- **`deviceState.revision` is per `(account, namespace)`, and that is load-bearing.**
  It exists so a `useMemo` reading values behind `threadReadMarker()` has a dependency it can name.
  A single global counter looked equivalent and was not: every draft keystroke bumped it, so the receipt scan re-ran on every character — most of the memoisation it was added to enable, undone.
- **An unread thread reply holds the room receipt back only while the receipt does not cover it** (ADR 0096, #1764).
  Anything new that stops the receipt at an unread thread must ask `threadAcknowledgement` first, or one unopened thread keeps the badge for good.
  It looks at every loaded reply, not only the one the summary names: that name is out of date after a reconnect, and it is the newest by `origin_ts`, not by arrival.
- **A thread read marker carries two positions, and they are not interchangeable.**
  `eventId`/`originTs` is a display position — where the thread's "read to here" line sits — and `arrivalThrough` is how far the panel had read in _arrival_ order.
  Display order is not arrival order (ADR 0089), so a backfilled reply is display-early and arrival-late, and deriving one from the other understates it: the receipt path then treats a reply the panel rendered as still unread, makes it a blocker, and the room badge never clears.
  Write both from one filtered set of shown replies, and never re-derive either by looking the other's event up in a slice — that also fails outright once the event pages out.
  A marker written before the field existed parses `arrivalThrough` as `null`, which reads as "no arrival evidence", not zero.
  The room page writes this marker too, without the panel being open, when a thread's newest reply is loaded and is the user's own: sending a reply reads the thread up to it, as on the homeserver.
  Both positions then come from that reply, so the room's receipt may also cover the replies that arrived before it.
- **"Loaded" and "settled" are different questions to ask a fetch.**
  `deviceState.hydrated()` means the data arrived; `hydrateSettled()` means the request finished, successfully or not.
  A read receipt waits for the first — a claim made on missing evidence is sent to the homeserver and cannot be withdrawn.
  A room badge waits for the second, because a repeating HTTP failure has no retry until the socket drops, and a badge frozen forever is worse than one cleared early.
  Two separate review findings were the same shape (`threads.error`, then device-state hydration); the terms are now shared between the two gates so a third namespace cannot be added to one and missed by the other.
- **Reconciliation waits for the markers.** Thread summaries come back before
  device state on a fresh load, so reconciling in between judges every thread
  against the _room_ marker and flags the ones whose replies are newer than the
  main timeline — a Threads badge that corrects itself a moment later, visible as
  a flash on every reload. An unhydrated namespace is "not known yet", not "no
  marker".
- **A thread member can be the room's receipt target, behind a gate** (ADR 0096).
  Thread members are hidden from the main timeline, so nothing the room view can name ever covers them — in a room whose arrival-newest events are all replies, the receipt stops below them and the badge returns on every load (#207).
  The panel may name its own arrival-max member when the room stream is at its live end **and has loaded** (`atEnd` starts `true` on a cold store, so the two are not the same check), and when its own slice reaches the thread's newest reply.
  **The bound is a window, not the room.** `threadReceiptCeiling` is the first _unread_ reply above the room view's own target belonging to a thread the panel is not showing; the panel names the highest member below it, **and so does the room view** — its target extends over read thread replies up to the same bound, which is the only thing that closes out a room whose newest events are all in threads.
  A panel names only its own thread and only while open, so reading two threads in the wrong order otherwise leaves the room one event short forever.
  **Read replies are exempt** — a thread marker covering one means it is not an obstruction, and without that exemption a room with two interleaved threads can never clear: whichever panel is open, the other's replies sit in the window, so reading them all changes nothing.
  No marker still blocks.
  Do not turn this back into "has the user read every thread here" — that version passed seven tests and never cleared a single badge on a dev server, because a real room is full of threads nobody opened this session, and their replies sit _below_ the room's own target where its receipt has already acknowledged them.
  The gate reads no marker, no summary and no unread state on purpose: each of those is a model of what the user has read, and each was wrong here in a different way.
  The window is a fact about the events in hand.
- **The room read marker is a _main-timeline_ position** (ADR 0048, ADR 0096 § 1), but `RoomDto.last_event_id` is `MAX(origin_ts)` over every event in the room, thread replies included.
  The summary-derived marker effect therefore skips a summary event the loaded slice shows to be a thread member, and lets the timeline effect name a main-timeline position instead.
  Without that skip the marker parks on a reply the main timeline never rendered, and — because `reconcileSummary` falls back to the room marker for a thread with no marker of its own — the fallback answers "read" for the very thread it came from, so the room badges while reporting no unread thread (#209).
  Only skippable when the slice can _show_ the event is a reply — so the effect is gated on `timeline.loading` (which starts `true` on a cold store), because the room list comes back from IndexedDB before the first timeline page and the check otherwise runs against an empty slice and seeds from the reply anyway.
  Gate on `loading`, **not** on emptiness: a loaded-but-empty or gap-filled slice is what this effect exists to serve.
  And because `advanceReadMarker` is forward-only, every account that opened such a room before this landed still carries the bad marker in device state — so `reconcileSummary`'s fallback withholds a room marker pointing at a thread member and substitutes the display-last main-timeline event.
  Withholding alone is not enough: no read position means `reconcileSummary` records nothing, which is silent in a different way.
- **A thread read in another client comes back as a receipt, not as device state** (`connectThreadReceipts`).
  Element sends a thread-scoped `m.read` (MSC3771) and it reaches us verbatim through ADR 0056's passthrough; axon's own receipts are always unthreaded (ADR 0096), so a `thread_id` on _our_ user's receipt can only have come from somewhere else — no echo suppression needed, unlike the `device_state.changed` paths.
  Write it through to a `thread_read_markers` entry rather than just clearing the in-memory flag: nothing backfills a receipt missed while no client was connected, so a session-scoped clear is undone by the next reload (#213).
  Receipts are **not** live-only, though, and this bullet used to say they were.
  Sliding sync can redeliver the user's standing receipts and ADR 0056 forwards them verbatim, so a receipt sent years ago arrives looking like news; written through, it becomes a per-thread marker that `reconcileSummary` trusts at any age, and every later reply in that thread lights up the drawer for good (PR #388).
  Only a receipt whose homeserver `ts` falls at or after the moment the socket last opened is acted on, and that cutoff moves forward on every reconnect — a receipt first seen after a drop is a redelivery however recent its stamp.
  See ADR 0096's "Follow-up: replayed threaded receipts".
  The sibling live-reply gate in `connectLiveThreadUnread` still takes its cutoff once, at wiring time: #396.
  `thread_id: "main"` is the room stream, not a thread, and is ignored — acting on it would be a claim about a read position that has its own owner.
- **Debounced device-state writes need an unload flush.** Every write — draft, read marker, thread read marker — sits behind an 800 ms debounce, and `flushPending` was wired only into the auto-refresh path (ADR 0087), which additionally returns early in dev.
  A reload inside that window silently dropped the write, which presented as a thread the user had just opened coming back unread.
  `connectDeviceStateFlush` listens on `visibilitychange` and `pagehide`.
  When testing this, note that a default 1 s `vi.waitFor` is satisfied by the debounce firing on its own — the assertion has to land well inside 800 ms or it passes with the listener removed.
- **Async work in `RoomPage` outlives its own world.** The page does not remount
  across a room switch or an `?event=`/`?thread=` change (ADR 0085), so every
  `await` inside an effect can resolve after the user has moved on — a second
  search hit, another room, a closed panel. Anything that acts on the result must
  re-check identity first, against a **render-bumped generation** covering the
  account, room, anchor, and thread the page is currently showing. The generation
  does not change when the page unmounts, so work that can navigate also needs an
  **effect-cleanup flag** and must check both immediately before routing. Two
  things that look like they'd work and don't: the closure's own `location` (the
  router hands each render its own object, so a stale continuation still sees
  the URL it was created for and passes the check), and comparing serialized
  paths (see the encoding trap under Testing traps). Found repeatedly in the
  #136 review — first as an in-page race, then across account changes and page
  unmount.
- **Ask the operation, not the store.** `error`, `atEnd`, and `events` describe
  the store, not your call. `error` is written by sends, edits, reactions,
  redactions (`mutate`/`mutateWithResult`) and `RoomPage`'s re-decryption retry;
  `refreshHead` declines to move a slice parked in history (the WCR-05 rule)
  without touching `events`, `error`, or `reachedEnd`, so a decline is
  indistinguishable from a success in every signal it leaves behind. When you
  need to know whether _your_ call did anything, the call has to say so —
  `loadLatest` resolves to whether a head page was applied for exactly this
  reason. Two separate bugs in the #136 review came from inferring it, one from
  each of those signals. The corollary is a design rule, not just a caution: when
  a third guard is going into the same function, the thing that's missing is
  usually an API that answers the question, not another check.
- **Live ephemerals** (`src/stores/ephemeral.ts`): `ephemeral.passthrough`
  frames are live-only overlays. `m.typing` is whole-list replace per room,
  self-expires, and clears on socket gaps. `m.receipt` is parsed from Matrix's
  nested raw content; the UI renders public read receipts only on the current
  user's own messages. Presence is still deferred.

## Guardrails (from the 2026-07 review)

Recurring failure modes from the M-W1–M-W8 review
(`docs/reviews/2026-07-web-client-review.md`); the WCR numbers below refer to
its findings. The repo-wide guardrails in the root `AGENTS.md` (notably
"user-entered text must survive a failed mutation" and "every view of server
state declares its freshness story") apply here too.

- **Keys go on the outermost element a `.map()` returns.** If a row needs a
  rendered sibling (a day separator), wrap both in `<Fragment key={id}>` —
  never a bare `<>`. Preact reconciles unkeyed fragments by index, so a
  prepend attaches per-row state (an open confirm, a picker) to the wrong
  row. (WCR-01; `RoomList.tsx` learned this once already.)
- **`openapi-fetch` rejects on network failure; only HTTP errors come back
  as the `{error}` envelope.** Every fire-and-forget call (`void
api.GET(...)`, a background `.then`) must attach a rejection handler: wrap
  it in `inBackground(...)` (`src/api/client.ts`) when failure needs no UI,
  or handle the rejection yourself when it does (`ServerStatus.tsx`,
  `EditHistory.tsx`). Corollary: a vitest run whose tests all pass but whose
  exit code is nonzero with an "Unhandled Errors" block is a **failing**
  gate; that block is the tripwire for exactly this bug class, never noise
  to ship past. (WCR-02/04.)
- **A store method that replaces or splices a signal-held collection must
  assume a sibling request is in flight.** Guard with a request-generation
  token and discard stale completions — two responses for the same resource
  can land out of order (pagination vs. reconnect gap-fill is the canonical
  interleaving). (WCR-03.)
- **Overlays follow one modal contract:** capture-phase Escape, focus saved
  on open and restored on close, Tab trapped inside. Use
  `useModalFocus()` (`src/components/use-modal-focus.ts`) for the focus
  half and a capture-phase `useShortcuts` Escape binding for the other;
  `Lightbox.tsx` shows both together. (WCR-14.)
  Encryption recovery, `SasModal`, and `DevicePicker` are ShellChrome overlays.
  Accounts requests the picker with `verification.openPicker` and requests recovery with the account-scoped `encryptionRecovery` signal.
  A reset shows the backup check first and passes its `revision` to `prepare_reset`; never word an `uncertain` report as safe.
  User Information starts a cross-user flow (`verification.startUser`) and opens it in the shell's modal.
  An incoming request (`needsAccept`) asks **Accept** or **Decline**.
  Closing the modal is no answer: the request stays in the inbox and open for the user's other devices, so never cancel it there.
  Once `needsAccept` is false it stays false, whatever an older snapshot says.
  Only an accept that failed to send sets it again.
  The shell gives encryption recovery priority, then SAS, then the device picker.
  These dialogs take priority over search, help, and the inbox.
  Do not remount `DevicePicker` from `AccountsPage`.
- **Android's Back button closes the pop-up on top** (#1590,
  `src/back-dismiss.ts`): a modal or context menu first, otherwise the newest.
  A modal gets this from `useModalFocus()`, which presses Escape for it, so its
  Escape binding must close it from wherever focus is. Anything else that opens
  over the page (menu, popover, side panel) calls `useBackDismiss(open, close)`,
  or Back backgrounds the app with it still showing. Pass `{ overlay: true }` if
  it covers the page.
- **Mobile overlay exits need a real-browser hit-test.** When a mobile flow
  opens content from an overlay or drawer — for example Settings back to a
  room, search result to a timeline, or Room Information member actions to a
  DM — add/update a Playwright layout spec that checks the destination pane's
  center with `expectPaneCenterUncovered()` (`e2e/helpers.ts`). A jsdom test
  and `toBeVisible()` can both pass while a stale fixed panel is still sitting
  on top of the timeline.
- **Composite in-memory cache keys join with `'\0'`** (as in
  `media-service.ts`), never a printable character — and always written as
  the _escape sequence_, never a raw control byte in source. A raw NUL sat
  in `device-state.ts` and rendered invisibly, making the code look like it
  joined on a space; it fooled the 2026-07 review into reporting exactly
  that (WCR-11's premise was this artifact, not a real space).
- **Never let "could not reach the server" discard a credential.** Only a
  server that _answered_ and refused may end a session — `OAuthRejectedError`
  vs `OAuthTransportError` in `src/auth/oauth.tsx`. Collapsing the two signed
  every OAuth client out on each deploy: the restart drops the socket, the
  reconnect refreshes an hour-old access token, and the refresh hits the
  process still restarting, so a 30-day refresh token died of a connection
  refused (ADR 0087). The same rule holds for any future credential path —
  a 5xx and a rejected `fetch` are "unknown", not "no".
- **Whatever serves `dist/` must 404 a missing `/assets/*`, not fall back to
  `index.html`.** The SPA history fallback is for routes; a content-hashed
  chunk is not one. Vite's own preview server rewrites _any_ unmatched GET
  whose `Accept` includes the wildcard — which is what `<script type="module">`
  and `import()` send — so a chunk deleted by a redeploy returns `200
text/html`, the browser cannot parse it as a module, and the app hangs with
  no useful error. Both servers that serve `dist/` are guarded:
  `vite.config.ts` via `configurePreviewServer`, and `deploy/web/Caddyfile` via
  a `handle /assets/*` block ahead of its `try_files`. Any new one needs the
  same. Verify with `curl -sI <origin>/assets/nope-abc123.js` — a `200` there
  is the bug.

## Freshness: the client's own build

Guardrail 8 in the root `AGENTS.md` ("every view of server state declares its
freshness story") applies to the bundle itself, not just to data. The story, per
ADR 0087:

- `src/stores/update-check.ts` polls `/version.json` — on live-socket reconnect
  (a deploy restarts the server, so this is the fast path), on
  `visibilitychange` to visible, on `online`, and every 15 minutes as a
  backstop. Every failure means "learned nothing", never "the build changed".
- `src/update-refresh.ts` owns the policy.
  Reload silently only when the user is away, has no unsent echo, and has no active encryption recovery dialog.
  Otherwise show `UpdateBanner`.
- `src/reload.ts` is the loop guard, and it is load-bearing. **Any new code path
  that reloads the document automatically must go through `reloadOnce`, with a
  target that names what it is reloading toward.** An origin whose
  `version.json` disagrees with the bundle it serves would otherwise reload
  forever, which is a far worse failure than the staleness being fixed. The
  guard keys on _(build we left, target)_ so one bad manifest does not disable
  refresh for the session, and caps total automatic reloads at `MAX_ATTEMPTS`
  per tab. `reloadNow` is for user-initiated reloads only.
- Adding a check trigger is cheap; adding an _automatic reload_ trigger means
  re-answering "what would this destroy?"
  Check `timelines.hasUnsentWork` and active encryption recovery before and after `deviceState.flushPending()`.
- **The whole mechanism is off under `vite dev`** (guarded in `app.tsx`). A dev
  stamp is a git hash plus `-dirty`, read once at server start, so it moves with
  your working tree; without the guard, restarting the dev server after a commit
  would make every open tab decide a new build had shipped. A self-refreshing
  dev tab is Vite — an HMR full reload, or the "optimized dependencies changed"
  reload after a dep re-optimize — not this. Every reload this code performs
  logs under `[axon:update]` first; filter on that before suspecting it.

## Diagnosing reports that only reproduce on someone else's device

The loop is in `docs/adr/0077-web-on-device-perf-readout.md`; the tooling is
**Settings → Advanced → Debug → Performance instrumentation** (no URL editing, no
tethering to a Mac). Ask for a screen recording, read the on-screen readout out
of the video, and measure the behaviour from the same frames. These are the
lessons that cost the most time in the ADR 0076 investigation:

- **Try the scripted reproduction before asking for a recording.**
  `playwright.config.ts` has a **WebKit project at the iPhone 13 profile**
  (viewport, UA, scale factor, touch), added by ADR 0071 and running here on
  Linux — no Mac, no device. Layout bugs are input-independent, so a spec that
  scrolls and records an element's `getBoundingClientRect().top` measures a
  shift directly, in seconds per iteration. The ADR 0076 investigation ran nine
  record-and-analyse cycles to measure what `page.evaluate` would have returned
  as a number. Keep the device loop for what only a device can show: CPU-bound
  behaviour, real momentum scrolling, and confirming a fix in the reporter's
  hands.
- **Instrumentation must be live before the thing it measures.** `App` applies
  the stored `perfMarks` preference in an effect, which is far too late for
  anything marked while the service graph is built — those marks are dropped
  silently. `createServices` therefore applies it up front. Two things hid this
  for a while: `?perf=1` latches inside `perfEnabled()` before any store exists
  (so the e2e lane never saw it), and `setPerfEnabled` mirrors the flag into
  `sessionStorage`, which survives navigations within a tab — so only a genuine
  **relaunch**, which clears it, reproduces. A spec must clear `sessionStorage`
  immediately before the load it measures; any intervening load re-arms it.
- **The room-list boot has a one-line summary** (`boot:room-list`, ADR 0085
  phase 2): `hydrate`, `rows`, `net`, `saved = net - rows` — milliseconds since
  navigation, so they read against each other directly. Turn on Settings →
  Advanced → Debug → Performance instrumentation, load twice, and read the second load's
  line off the recording; `saved` is the blank time the cache removed, and a **negative
  `saved` means the network won and the cache bought nothing on that load**.
  Its absence is data too: a resumed tab runs no new document, so only cold
  opens emit one.
- **Instrument for the device that has the problem.** iOS Safari has no
  on-device console, so a mark only a desktop console can reach does not help
  with the reports that most need help. `PerfOverlay` draws the tail of selected
  marks over the app precisely so a recording captures the numbers and the
  behaviour they explain in the same frames. When adding instrumentation, ask
  whether the reporter could read it.
- **Instrument the app before theorising about the engine.** Every
  browser-behaviour hypothesis in that investigation was wrong — missing WebKit
  scroll anchoring, inertial scrolling overriding `scrollTop`, the correction
  causing the jump — and every actual defect was ours. Reading a value back
  after writing it (`applied === requested`) falsified a day of theory in one
  recording.
- **"Stuck on a placeholder after switching networks" is two bugs, not one.**
  A WiFi→cell handover on iOS leaves the old TCP connection bound to an
  interface with no route, and because neither peer sends a FIN or an RST
  nothing reports it. That breaks two layers at once, and fixing either alone
  leaves the report alive. The **socket** never fires `close`, so the drop path
  never runs and `connection` still reads `live` while nothing arrives —
  `live-connection.ts` therefore also replaces the socket on `online`, on a
  foregrounding after `REVIVE_AFTER_HIDDEN_MS`, and on `HEARTBEAT_TIMEOUT_MS`
  of silence, since none of those three alone covers a handover the page slept
  through. Separately, an **HTTP request** issued across the switch never
  settles at all, and a request that never settles is the only thing that pins
  "Loading rooms…" or "Loading messages…" — every store clears its loading flag
  on a _rejection_. `API_REQUEST_TIMEOUT_MS` (`api/client.ts`) is what turns
  the hang into a rejection (not `platform/tauri.ts`'s longer, media-covering
  `REQUEST_TIMEOUT_MS` — both exist, and the shorter one decides). When triaging a report like this, establish which of
  the two you have: stale content that never updates is the socket, a
  placeholder that never resolves is the request.
- **In WebKit, a signal on a `Request` does not bound the request.** Measured
  in Playwright's WebKit, two separate failures. First, aborting fails a
  request still waiting for headers but never a body that stalled after them.
  Second, the chain `AbortSignal.any` builds can be garbage-collected, after
  which the deadline fires and nothing hears it. A listener on `request.signal`
  missed it 2 times in 10 under allocation pressure; a listener on the deadline
  itself missed it 0 times in 10. So `fetchWithinDeadline` (`api/client.ts`)
  races the headers and the body against the deadline directly, and the signal
  on the `Request` only serves to tear the transport down. Chromium, Firefox,
  Node and jsdom all abort correctly, so only a WebKit e2e run can catch a
  regression (`e2e/stalled-body.spec.ts`). When testing this with a stalled
  server, destroy each stalled response once the measurement is done: over
  HTTP/1.1 a held response keeps its connection, six fill the per-host pool, and
  later requests then hang waiting for _headers_, which looks like the bug
  without being it.
- **Confirm the deployed bundle contains the fix before debugging it.** Mark
  names are string literals and survive minification, so
  `(await (await fetch(src)).text()).includes('some:mark:name')` settles it in
  one line. A stale deploy looks exactly like a fix that does not work.
  A pasted telemetry capture answers it without a fetch. Its session header
  names the build (`build=`), and the client that wrote it (`shell=` and
  `display=`). Check that too: the packaged app and the home-screen web app
  share an icon, and a capture from one was once diagnosed as the other.
- **A video is a measuring instrument.** Frame extraction plus 2D phase
  correlation gives per-frame displacement. Two traps: 1D row-mean profiles
  alias against the ~50px message-row pitch, and only near-still frames yield
  meaningful displacements — a collapsed correlation peak (< 0.5) means the
  content was _replaced_, not moved (a page landing, a slice replacement).
- **The overlay is a ten-line buffer.** A chatty mark crowds out everything
  else; a chain that re-armed on every scroll frame once hid the very marks
  under investigation. Curate `OVERLAY_PREFIXES` (`src/perf.ts`) when adding.
- **`body { position: fixed; inset: 0 }` does not stop iOS Safari scrolling the
  document.** It is widely recommended for exactly that, and it was committed
  here on that reasoning, but measured on a real iOS 26.5 simulator it prevents
  nothing: dragging `.timeline` with the soft keyboard up still drove
  `window.scrollY` to 150, then 202, then 237. What held the layout then was
  the reactive `window.scroll` reset in `app.tsx`, itself later removed (below).
  The rule was reverted; do not re-add it on the theory that it prevents the
  scroll without measuring first.
- **`keyboard:page-scroll-observed` is the oracle for that whole class of bug.**
  (It was `keyboard:page-scroll-reset` while the correction existed.) It only
  fires when the `window.scroll` listener in `app.tsx` finds a non-zero
  `window.scroll*`, so _any_
  occurrence means something still scrolled the document. A preventive fix is
  proven by that mark's **absence** under a real keyboard-up drag — not by a
  screenshot looking right, which only shows the post-correction frame (the
  reset lands within ~2ms, so stills essentially never catch the bad frame).
- **The reactive reset cannot make the artifact invisible, and a 60fps recording
  shows why.** On a real iPhone, raising the keyboard displaced the whole shell
  by ~211 CSS px (the mark recorded `offsetTop=245`), leaving a band of page
  background above the topbar. The reset fired and `offsetTop` was back to 0
  within 9ms — but the _screen_ kept showing the displacement for another
  **167ms**, decaying smoothly frame by frame (211 → 188 → 166 → 139 → 114 → 85
  → 60 → 39 → 22 → 10). Nothing on our side animates that: no
  `scroll-behavior: smooth` anywhere, and `.shell` has no `transition` on `top`
  despite being positioned off `--app-viewport-top`. The decay is therefore
  engine-side — Safari easing its own viewport adjustment while the keyboard
  animates in, which means
  writing `window.scrollTo(0, 0)` retargets a value the compositor is already
  animating and does not cancel the animation. Correcting after the fact is
  therefore structurally incapable of removing this; only stopping the scroll
  from being initiated will. Untried lever: the seven programmatic
  `textarea.focus()` calls in `Composer.tsx` could pass `{ preventScroll: true }`
  — but note that only affects _programmatic_ focus, so it does nothing for a
  plain tap into the composer.
- **The correction _was_ the jitter.** Settled by a mark-proven A/B on a real
  iPhone, through a "Correct iOS keyboard page drift" checkbox that renamed the
  mark to `page-scroll-observed` when off, so a recording proved which arm ran.
  Correcting: `offsetTop` oscillates 26 → 2 → 7 → 12 → 21 → 4 → 6 → 9 every
  frame, 15 measurable shell excursions in one capture, keyboard-raise transient
  366 CSS px over 183 ms. Not correcting: `offsetTop` settles to 414–417 and
  stays, 3 excursions, raise transient 130 CSS px over 83 ms. The mechanism is a
  feedback loop — `scrollTo(0, 0)` moves `visualViewport.offsetTop`, which is
  what `--app-viewport-top` positions `.shell` from, so each correction shoved
  the shell and Safari pushed back. `.shell` already compensates for the offset
  correctly on its own; the reset was fighting a fix that worked. It was
  defaulted off, then removed with its checkbox (ADR 0148's Settings work); the
  listener now only records the mark. The lesson generalises: before adding a correction, check whether
  something downstream already compensates, or the two will fight at frame rate.
- **What is still unsolved there, and the one untested lever.** With the
  correction off, a keyboard _raise_ still displaces the shell ~130 CSS px for
  ~83 ms, plus occasional single-frame blips of <= 15 CSS px that sit at the
  perceptual floor. That residual is a different failure from the feedback loop
  above: it is observation lag. Safari animates the viewport, the app learns
  about it from `visualViewport` events and writes `--app-viewport-top` from JS,
  so a JS-positioned shell can never be frame-perfect against a
  compositor-driven animation. The only lever that removes the observation step
  is making the _layout_ viewport track the keyboard —
  `interactive-widget=resizes-content` in the viewport meta of `index.html`.
  It was tried once and backed out, but **treat that as untested, not
  disproven**: the capture it was judged on had no perf marks, so the blank
  screen it correlated with was never tied to the meta, and the reasoning that
  it "worked" (`innerHeight` collapsing to the visual height) was wrong —
  `innerHeight` moves with `offsetTop`, so it said nothing either way. If it is
  retried, A/B it with the Settings checkbox and read the marks; a blank app is
  the specific risk to watch for. Weigh it against the fact that the residual is
  motion _during_ the keyboard animation, when motion is expected — unlike the
  jitter while scrolling, which is what actually read as broken.
- **A long-lived `e2e/mock-server.mjs` must never be reused by the suite.** An
  old process accumulates state, and one left running for device testing once
  collected four copies of a message and broke a strict-mode locator in
  `shortcuts.spec.ts`, twice, looking exactly like a real regression. Worse, a
  process on the shared port can belong to another jj workspace and serve that
  workspace's `dist/`. Playwright therefore requires a fresh server and fails
  when 4599 is occupied. Set `AXON_WEB_E2E_PORT` to an unused port when the
  existing process must stay up.

## Driving a real iOS Simulator by hand

For the bugs the WebKit e2e profile cannot reach — anything involving the real
soft keyboard, which is what resizes the visual viewport. The recipe:

```bash
pnpm build                       # the mock serves dist/, so build first
node e2e/mock-server.mjs         # dist/ + a real /v1/ws on 127.0.0.1:4599
xcrun simctl boot "iPhone 17 Pro"
xcrun simctl openurl booted "http://127.0.0.1:4599/<ACCOUNT_ID>/rooms/%21room%3Ahs?perf=1"
```

The simulator shares the host network stack, so `127.0.0.1` reaches the Mac's
server directly — no LAN address and no rebinding needed. Sign in by pasting
`e2e-token` (what `signIn` in `e2e/helpers.ts` puts in `localStorage`);
`ACCOUNT_ID` and the room id are exported from the same file. `?perf=1` turns on
the overlay, which is the only readable instrumentation on iOS.

- **The soft keyboard needs two things, and silently no-ops with one.** Set
  `defaults write com.apple.iphonesimulator ConnectHardwareKeyboard -bool false`
  **and** have `Simulator.app` actually running — the preference is read by that
  app, so a headless/panel-only attachment keeps the hardware keyboard connected
  and no soft keyboard ever appears. The failure is quiet and misleading: the
  composer focuses, an accessory bar appears, the viewport shrinks by ~2px, and
  it all looks plausible while the keyboard-resize path never runs at all. Check
  for a keyboard-sized `keyboard:viewport-update` (714 → 377 on an iPhone 17
  Pro) before trusting any keyboard result.
- **A fast synthetic swipe often is not a scroll.** Single-vector swipes left
  `.timeline` untouched while looking like they worked; only a multi-point drag
  with real inter-point delays scrolled it. Verify the content actually moved
  between screenshots before concluding anything from a gesture test.
- **The Simulator needs a Metal-capable GPU.** Under virtualised macOS with an
  emulated adapter (Bochs/QEMU, ~7 MB VRAM) SpringBoard composites fine but
  WebKit paints pure black and `simctl openurl` times out — which reads as a
  hang or a wedged device and is neither. Check `system_profiler
SPDisplaysDataType` before debugging the simulator itself.

## Measuring the packaged shell

Safari in the simulator is not the shell. It has its own chrome, so its viewport
is shorter and its safe-area insets are different numbers — an iPad Pro 11" (M4)
reports `innerHeight` 1124 and a top inset of 0 in a Safari tab, and 1210 and 32
in the packaged app. Anything about safe areas, `viewport-fit=cover`, or what the
app does with the bottom edge has to be read out of the shell itself (ADR 0105).
The recipe, which needs no device and no signing:

```bash
pnpm build
pnpm tauri ios build --target x86_64        # or aarch64-sim on Apple silicon
xcrun simctl create "iPad Pro 11-inch (M4)" \
  com.apple.CoreSimulator.SimDeviceType.iPad-Pro-11-inch-M4-8GB \
  com.apple.CoreSimulator.SimRuntime.iOS-26-5
xcrun simctl boot   "iPad Pro 11-inch (M4)"
xcrun simctl install "iPad Pro 11-inch (M4)" \
  ~/Library/Developer/Xcode/DerivedData/axon-*/Build/Products/debug-iphonesimulator/Axon.app
xcrun simctl launch "iPad Pro 11-inch (M4)" org.matrixaxon.axon
```

- **`tauri ios dev` builds the app and then fails.** `** BUILD SUCCEEDED **`,
  then `Archiving app...`, then `ARCHIVE FAILED` on `ARCHS: parameter null or
not set` — it archives for `iphoneos` while you asked for a simulator. The
  `.app` under `DerivedData/axon-*/Build/Products/debug-iphonesimulator/` is
  finished and correct; install it with `simctl` and ignore the failure.
- **The shell is not `display-mode: standalone`.** It reports `browser`, and
  `navigator.standalone` is undefined. So `--app-standalone-composer-bottom-padding`
  and `--app-keyboard-accessory-inset` (`app.tsx`) are **never set in the
  packaged app** — they are the iOS home-screen PWA's, and only its. Do not
  reason about the shell's bottom edge from a rule that depends on them.
- **`gen/apple` is sticky, so regenerate it.** `tauri ios init` writes the Xcode
  project once and then leaves it alone, so a `tauri.conf.json` change reaches
  only the run that created it. `scripts/package-ios.sh` `rm -rf`s it every time
  for this reason; do the same by hand.
- **There is no way to rotate a simulator from the command line.** `simctl` has
  no orientation verb, and the menu item lives in `Simulator.app`, which needs a
  GUI session — an SSH session cannot even launch it. To measure landscape,
  copy the `.app`, rewrite `UISupportedInterfaceOrientations` and
  `UISupportedInterfaceOrientations~ipad` to the two landscape values,
  `codesign --force --sign -`, and install that: iOS presents an app rotated
  when it declares no portrait orientation, and the safe area follows the app
  window rather than the device. Note what this does not prove — a physically
  rotated device has not been compared against it.
- **The insets are not one number, and they are not symmetric.** Measured on
  iOS 26.5: an iPhone 17 is top 62 / bottom 34 in portrait and top 0 / bottom 20
  / sides 62 in landscape; an iPad Pro 11" (M4) is bottom 20 in portrait and 25
  in landscape; an iPhone SE has none at all. `e2e/safe-area.spec.ts` carries the
  full table, and is where a fresh measurement goes.
- **A phone in landscape is on the tablet branch.** 874pt wide clears the 48rem
  breakpoint, and an iPad mini in portrait (744pt) does not. Neither is an edge
  case worth skipping: they are the two form factors where a fix applied to one
  branch and not the other shows up.

## Test environment gotchas (all discovered the hard way)

- jsdom under Node 25 exposes `window.localStorage` as a bare object —
  inject `memoryStorage()` from `src/test/memory-storage.ts` instead.
- msw handler paths: use `:param` segments for ids containing `$`/`:`
  (Matrix event/room ids) — literal or percent-encoded paths don't match.
- Generated free-form objects (`content`, `relates_to`) type as
  `Record<string, never>`; test fixtures take them loosely and cast
  `as unknown as EventDto`.
- preact-iso's `Router` type wants ≥ 2 children; add a `default` route.
- Run pnpm from this directory — from the repo root it fails with
  `ERR_PNPM_NO_PKG_MANIFEST`.

## Server gaps this client already accounts for

- **ADR 0030 `sync_state`** is unimplemented server-side. The accounts UI
  reads it opportunistically through one typed extension
  (`src/stores/accounts.ts`); when the server adds the field, `gen:api`
  makes it real and the extension alias gets deleted. Tracked in the parent
  repo's issues.
- `is_direct` is on `RoomDto` (ADR 0103).
  `isLikelyDm` reads that flag.
  Titles never need `/members`: an unnamed room, direct or not, is titled by the server's calculated `display_name` (ADR 0118), kept live by `room_display_name.changed`.
  A refresh never fetches `/members` (issue #992).
  The DM peer avatar is the one `/members` read a row makes: each rendered row, and the room info panel, calls `rooms.hydrateDmAvatar` for a direct room with no avatar of its own, named or not (`wantsDmPeerAvatar`).
  Never move that read back onto the refresh or loop it over the whole list: an account has thousands of rooms and hundreds of DMs.
  Return its release from the effect: a read still queued when the row unmounts is dropped, so a fast scroll does not leave the rows on screen waiting behind those scrolled past.
  The room-list cache keeps each answer only as a first paint: every rendered row still re-reads once a session, and a live `m.room.member` event in a DM whose row has asked re-reads it at once.
  Never trust a cached peer avatar for longer: Axon serves an avatar's media only while the room's current state names it, so a superseded one 404s and the row falls back to the letter.
  A roster without exactly one other member is no answer and is not cached.
  `createDm` checks the roster of an unnamed room that is not marked direct, so an existing DM missing from `m.direct` can still be reused.
  Shortcuts prefer a confirmed encrypted DM, fall back to an existing DM, and create an encrypted DM if there is none.
  The Start Direct Message form supplies an explicit encryption choice, and automatic reuse requires a confirmed match from room metadata.
  The rooms store keeps a DM start pending for its account and recipient across navigation.
  The form drops stale completion results independently of the pending request.
  If no room matches and a candidate’s encryption is unknown, the form offers to open the existing DM, retry the check, or explicitly allow creation.
  Favourites and low priority are the Matrix tags `m.favourite` and `m.lowpriority`, both written by `stores/favourites.ts`.
  The room menu (`components/RoomMenu.tsx`), Room Information and the slash commands all go through it.
  Keep them in that one store: a second writer would race its optimistic tag list. A room tagged both ways counts as a favourite (`roomPlacement` in `stores/room-list.ts`).
  Space-rail order is the instance preference `space_order` (`stores/space-order.ts`).

## Roadmap position (ADR 0046 table)

M-W1–M-W8.5 are done (M-W7 was built before M-W6
deliberately — messaging is pure HTTP; M-W8.5, media send, was unblocked late
by M15's upload API and so sits between M-W8 and M-W9). Remaining: **M-W9**
(sender-trust glyphs / bundle inspector;
self-verification and cross-user SAS have landed), **M-W10** (search UI over `GET /v1/search`, deep-linking via
`?event=`), **M-W11** (hardening/a11y/parity audit), **M-W12** (Tauri —
no service workers, `document.cookie`, or `window.open` anywhere, ever).

## Testing traps

- **Never hand a jsdom `Blob`/`File` to `new Response(...)` in a fixture
  either.** The constructor goes through undici's `extractBody`, which calls
  `.stream()` on the body — and a jsdom `Blob` has none, so the _fixture_
  throws `object.stream is not a function`, the code under test catches it as
  an ordinary network failure, and the assertion that fails is several lines
  from the cause. Which `Blob` is global depends on the jsdom/Node pairing, so
  this reproduces on some machines and not others — it looked like a
  pre-existing failure on `main` for a while, and was a local one. Build
  response bodies from bytes (a `Uint8Array`, or `HttpResponse.arrayBuffer`).
- **A jsdom `File` is not undici's `Blob`.** Hand a `File` to `fetch` as a
  request body under vitest, or to `Platform.upload`, and the body arrives at
  msw as the literal string `"undefined"` — the `Content-Type` still comes through, so the request _looks_
  right and only the bytes are silently wrong. Upload **bytes** therefore cannot
  be asserted in a unit test; `e2e/media-send.spec.ts` exists to assert them in
  a real browser (it compares a digest, since media is binary). Unit tests may
  still assert the query params, the headers, and the failure mapping.
- **`tsc --noEmit` is not the typecheck.** Only `pnpm build` (`tsc -b`) uses the
  project's real config. The generated schema types an event's `content` as
  `Record<string, never>`, and `--noEmit` waves through assignments to it that
  the build rejects — which is why local echoes cast (`as unknown as
TimelineEvent`).
- **The e2e lane serves `dist/`, not your source** — deliberately, so the specs
  and the ADR 0071 perf numbers describe the artifact that actually ships
  (minified, bundled, `import.meta.env.PROD`), which a dev server would not.
  The cost is that a source change is invisible to Playwright until the build
  runs again, and a stale bundle reports a fix as broken or a break as fixed,
  silently. `test:e2e` therefore builds first; if you invoke `playwright test`
  directly, build first yourself.
- **One e2e mock server serves the whole Playwright invocation.** It is fresh at
  the start, but still outlives each individual spec file. A spec that appends
  to its seeded `timeline` array pollutes every later spec; `send-media`
  deliberately only broadcasts and records for `/events/:id`.
- **A fixture that uses the same helper as the code agrees with it by
  construction.** A URL check compared `window.location.pathname` against
  `localRoomHref`, which runs the room id through `encodeURIComponent` — but a
  browser keeps the literal `:` of `!localpart:server` in a path, so the
  comparison was permanently false in every real browser and passed in every
  test, because the fixtures seeded the URL through that same helper. Seed
  anything that crosses the browser boundary — paths, ids, encoded params — the
  way the browser presents it, not the way our code writes it.
- **Run a new regression test against the unfixed code first.** A guard that
  reads the wrong state passes its test for the wrong reason, and looks correct
  while doing nothing. Every regression test added in #136 was checked this way,
  which is how two silently-inert guards were caught before review — including
  one whose test passed until the fixture stopped sharing an encoder with the
  code it tested.
- **`e2e/media.spec.ts` is flaky here:** headless `IntersectionObserver`
  sometimes never fires, so lazy-loaded media stays a skeleton and no proxy
  fetch is issued. It reproduces on unmodified code — don't chase it as a
  regression in your diff.

## The demo recording lane

`e2e/demo/` drives the ADR 0086 demo videos against a **real** seeded axon
(`smoke/local-stack --corpus`), not `mock-server.mjs`. It has its own config
(`playwright.demo.config.ts`) and its own `testIgnore` line in
`playwright.config.ts`, so `pnpm test:e2e` and the PR gate never collect it.
Procedure, env vars and the WebM→MP4 step are in [README.md](README.md)
§ Demo recording; what each scene covers is `docs/demo-coverage.md`.

It is not a test lane and is not a CI gate — it needs Docker and several
minutes — but its scenes are the only thing that walks these render paths
against a real backend, so a scene that stops passing is a real finding.

## Definition of done for a UI change

The milestone bar below is for a milestone. This is the bar for any PR that
changes what the client renders — `src/pages/`, `src/components/`, CSS, or the
stores behind them. Playwright is deliberately **not** in the pre-push hook (ADR
0092: browsers and minutes), so it is on you rather than on the gate.

- **Run `pnpm test:e2e` before pushing** a change to rendering or interaction.
  `web-e2e.yml` gates the PR on chromium, firefox and webkit-desktop anyway; the
  local round trip is minutes, and a CI round trip is not. It builds first, which
  matters — see "the e2e lane serves `dist/`" under Testing traps, and kill any
  long-lived `e2e/mock-server.mjs` before you start.
- **Anything whose failure mode is layout or a real browser API needs an e2e
  spec, not a jsdom test.** Viewport and keyboard geometry, scroll anchoring,
  `IntersectionObserver`, history and reload classification, and upload bytes are
  all invisible to jsdom — it will report your code correct. This generalizes the
  root `AGENTS.md` rule about `expectPaneCenterUncovered()`, which is one
  instance of it. Everything else stays a vitest interaction test, which is
  faster and more precise.
- **Layout, scrolling, or composer changes run the iPhone profile too:**
  `MOBILE_E2E=1 pnpm exec playwright test --project=webkit-iphone`. CI runs that
  project on every web pull request, but the narrow layout shows one pane at a
  time, so a spec written against the desktop's two panes (a room list beside
  Settings, say) fails only there. Run any new spec under it. A failure on `main`
  that does not pass on retry opens a `web-e2e is failing on main` issue
  (`web-e2e.yml`); a test that merely flaked does not.
- **A rule that reaches a screen edge names its owner, and only one of them
  does** (ADR 0105). Read the bottom inset from `--safe-bottom`, never from a
  second `env()` call, and check nothing above you on the path already pays it —
  that is exactly how #460 shipped. `e2e/safe-area.spec.ts` replays nine measured
  form factors and fails on a second owner; run it, and if you have changed what
  the shell does with an edge, re-measure on a simulator (§ Measuring the
  packaged shell) and update its table with the date.
- **A change that only touches stores, api, or types** does not need any of this;
  `pnpm test` covers it.

## Definition of done for a milestone

`pnpm test && pnpm lint && pnpm format:check && pnpm build` all green; the UI
bar above met for anything the milestone renders; new
logic has unit tests (stores) and interaction tests (pages, msw-backed);
README status paragraph updated; a human pass against the live server
(read-only outside the test room); **`docs/demo-coverage.md` updated in the same
PR if the change touches anything a demo scene renders** — a capability that
never reaches a demo is invisible twice, absent from the videos and unexercised
by the driver that would notice it breaking (ADR 0086); one commit on a jj
bookmark stacked on the previous milestone, described but not pushed unless
asked.
