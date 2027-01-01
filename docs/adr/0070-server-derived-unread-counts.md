# ADR 0070 — Persisted per-room unread counts

## Context

A freshly loaded or reloaded web client can show a durable "unread dot" from
its own locally-persisted read markers (ADR 0048, ADR 0067), but it cannot
show a *numeric* unread count until it has personally observed live message
events in the current session: `RoomDto`'s only activity signal was
`last_activity_ts`, an unfiltered `MAX(origin_ts)` over every event type, and
the web client's own unread counter (`stores/unread.ts`) is live-only,
resetting to zero on every reload. Issue #313 asks for a real,
server-persisted count so a fresh session shows the right number immediately.

Real Matrix unread/notification state is **per-room derived state**, not an
ephemeral event, so the M18 ephemeral-passthrough path (ADR 0056) — a raw,
lossy, no-replay forward of allowlisted `m.typing`/`m.receipt`-style events —
structurally cannot carry it: there is no ephemeral event to forward, and ADR
0056's passthrough only carries per-event `content` verbatim, not a room-level
counter.

The scope of this ADR is **server-only**: expose the data through `RoomDto`
and a new live WS frame. Web-client consumption (retiring
`stores/unread.ts`'s live-only counter, `hasRoomUnread`'s reload-resetting
heuristic) is a deliberate follow-up, not covered here.

## Decision

### Source of truth: matrix-sdk's client-side counters

Axon's `matrix-sdk` dependency (v0.18.0) already computes per-room unread
notification and mention counts locally:
`Room::num_unread_notifications()` and `Room::num_unread_mentions()`. These
counters are derived from the SDK's synced room state and read-receipt state,
and match the unread badge semantics Matrix clients expose. Axon does not
reimplement read-position tracking over the `events` table; it captures and
persists values matrix-sdk already computes. This keeps the SDK as the single
source of truth for unread-count semantics, rather than introducing a second,
Axon-maintained read-position model that could drift from the real receipts
the existing `POST …/rooms/{room_id}/read` endpoint (ADR 0067) already writes
through to Synapse.

The first implementation used `Room::unread_notification_counts()`, which
reads the sync room-summary `unread_notifications` counters. Live testing
against Synapse showed those summary fields stayed at zero in Axon's
sliding-sync path even when Synapse's `event_push_actions` table had 14
notification rows after the user's read receipt, and other Matrix clients
(Element, Element X, gomuks) displayed the room as unread. Switching to the
SDK's client-side counters made Axon's `/v1/rooms` counts and
`unread_counts.changed` frames match those clients.

*(Amended by issue #1639.)* Axon's vendored matrix-sdk never counts reactions,
encrypted or not, decrypted poll votes, or redactions, whatever the push rules say.
The "All messages" setting is a room rule that matches every event type, so removing a reaction, which sends an `m.room.redaction`, raised the badge with nothing new to read.
Other events that a rule matches still count, such as a change of pinned messages.
The web client hides most of those by default and cannot name a hidden event in a receipt, so opening the room may not clear the badge they raise (issue #1651).
The counts can therefore be lower than another client's.

*(Amended by issue #1313.)* Nor does it take the user's own profile change as a read position.
matrix-sdk otherwise treats every event the user sends as an implicit read receipt, and a new display name or avatar sends one to every joined room.
On production, one such change put a new read position in about 5,900 rooms.
Counts lost that way before the fix do not come back, because the SDK has saved the profile change as the room's read position.

### Capture mechanism: a watcher task, not a request-time query

A new `watch_unread_counts` task in `crates/axon-sync/src/engine.rs` (same
pattern as `watch_sender_trust`/`watch_verification`): the in-memory dedup
cache is seeded from whatever is already persisted (`Store::room_unread_counts`)
before anything else runs, so a restart's startup sweep only re-upserts and
re-broadcasts rooms whose counts actually changed since the last run — not
unconditionally every joined room. The watcher then subscribes to
`Client::room_info_notable_update_receiver()`, then runs the (now-seeded)
startup sweep over every currently-joined room (`client.joined_rooms()`), so
a notable update that lands mid-sweep is queued on the receiver rather than
missed — replaying it afterward is a harmless no-op once
`capture_unread_counts`'s dedup check sees the sweep already observed the
same value. Sweeps (both this startup one and the periodic backstop below)
run with a small bounded concurrency rather than one Postgres round trip at a
time, and prune stale state for rooms the account has since left — both the
in-memory dedup cache and, via `Store::delete_stale_room_unread_counts`, the
persisted `room_unread_counts` row itself, so a left room's row doesn't sit
in the table forever (previously only `ON DELETE CASCADE` on account
deletion cleaned these up; harmless — `list_rooms` already filters left
rooms — but unbounded growth for a long-lived account that churns through
many rooms).

Live testing turned up two faults in that sweep, both of which fire on
process start, and both now corrected. First, **pruning ran against a room
list that had not loaded yet.** `client.joined_rooms()` is only authoritative
once the SDK has hydrated the account's rooms; on the startup sweep it can
return a handful or none, and `delete_stale_room_unread_counts` then deletes
every row for a room absent from that list. On a 1755-room account the
startup sweep left five rows standing and re-inserted 758 over the following
second — so every restart destroyed the persisted counts this ADR exists to
provide, and a fresh client load got nothing to read until the values were
re-derived. Pruning is housekeeping with no urgency, so the startup sweep no
longer prunes at all; only the periodic re-sweep does, five minutes in, and
it skips pruning when the room list comes back empty rather than treating
that as "the account has left every room".

Second, **matrix-sdk's counters are not always trustworthy at the moment they
are read.** `RoomReadReceipts` carries a `pending` ring buffer of receipts
the SDK could not match to an event in the room's in-memory linked chunk;
while one sits there, the counts beside it were computed from a *fallback*
anchor, because `select_best_receipt` settles for the most recent event it
can find in the chunk when the real receipt's target is missing, then counts
everything after it. Restarting rehydrates the event cache and can lose the
previous anchor, so a silent room reports fresh notifications: in one
observed restart, eleven rooms went nonzero in the same second with newest
events between 23 minutes and nearly two days old, one of them reporting 32
notifications against four hours of silence. `capture_unread_counts` now
declines to *raise* a count while `pending` is non-empty, while still
accepting a decrease so a room already carrying a bad count self-corrects.
The accepted cost is that a genuine new message arriving during that window
has its count held back until `pending` drains and the next re-sweep runs.

*(Amended by issues #507 and #1313.)* Nothing guarantees that `pending` drains.
A receipt matches only an event in matrix-sdk's event cache, and history backfill bypasses that cache (ADR 0043), so the hold could last for good and the room showed 0 unread.
Two things now end it:

- A pending receipt that provably precedes the active one does not hold the counts (#507).
  The proof compares `arrival_order` (#1612), not `events.id`.
  History paged in after a join has higher ids than the join, so by `id` a receipt on an older message looked newer than the join, and the hold never ended.
- Otherwise `axon-sync`'s `receipt_settle` worker pages the room's event cache back until the receipts match or are provably stale.
  One attempt asks the homeserver for at most 10 pages of 50 events.
  Chunks the event cache already has on disk send no request, so they do not count as pages; at most 100 are loaded.
  matrix-sdk then recounts in the homeserver's own order.
  This also covers history stored before `arrival_order` existed, whose place Axon cannot tell.
  Receipts whose events it does not reach are logged and not tried again until a new one arrives or Axon restarts; until then, a rise in that room's counts stays held.

Only rooms whose counts are held are paged, so the cost does not grow with the number of rooms.
Each `/messages` request goes through the homeserver load gate and is sent once, without the SDK's own retries.
A room whose page fails waits as long as history backfill would make it: 15, 30, then 60 minutes after timeouts, which is never less than the gate holds the slot (ADR 0122), and a day once it is parked (ADR 0121).
These waits are kept in memory only.

*(Amended by issue #1725.)* A decrease is not always accepted either.
matrix-sdk counts only the events it has in memory, and a restart or a limited sync leaves only the newest chunk of the event cache there.
If the read position is in an older chunk, the next event makes the SDK count that newest chunk alone, and the count falls although nothing was read.
So when a count falls, `capture_unread_counts` checks whether the read position's event is in memory:

- If it is, the fall is real and is not held.
  This covers a read on another client that names an event in memory, such as the newest one, because the SDK then takes that event as the read position.
  If the counts changed during the check, the capture that follows the change stores them.
- If it is not, the SDK's count leaves out unread events, so the fall is held, and `receipt_settle` loads the older chunks as described above.
  The SDK then recounts from the read position, and that count is stored, also if it is lower.
  An unmatched receipt does not change this, even one the worker has given up on: it loads the read position again without looking for that receipt again.
  The same goes for a rise that is held while the read position is not in memory.

A hold can last long: a failed page waits as above, a read position may be further back than the worker pages, and a room that was never read has no position to load.
New messages must still raise the count then, or push routing, which sends on a rise, would miss them.
So Axon keeps the stored counts and the SDK's counts from when the hold began, and adds what the SDK's have risen by since.
That difference is made of new events only if both of the SDK's counts cover the same older events.
The comparison therefore starts again, from the counts stored by then, in two cases:

- The oldest event in memory is another one, so older events were loaded or unloaded.
- One of the SDK's counts is lower than at the start of the comparison.
  On a limited sync the SDK counts first and unloads the older chunks after, without counting again.
  A comparison that starts then has a count that includes the unloaded events, and the next message makes the SDK leave them out.

Messages that arrive in an update that starts a hold, or starts the comparison again, are not told apart from the others in the newest chunk.
After a limited sync during a hold that is two updates: the limited sync and the one that follows it.
If the one that follows brings more messages than were unloaded, the count does not go below the start, and it rises by too little instead.
All of these messages are counted once the read position is loaded.
If it cannot be, the count stays that much too low, and a notification for such a message is sent only with the next rise.

A count can also stay too high if the read position cannot be loaded, for instance after a read on another client that stopped at an event not in memory, or when a message that was counted before the comparison started is deleted.
Reading the room to its end on any client corrects either, since that names an event in memory.

A count can be too low without any hold.
Axon starts this only when a count falls: if the newest chunk alone holds as many unread messages as the stored count, or more, nothing shows that older ones are missing.
Checking every room for that would open the event cache of each one.

Rooms bridged by mautrix are hit disproportionately, which is what surfaced
this: a bridge's portal creation backfills the pre-existing conversation with
its real (older) timestamps *after* the room's own creation events and after
the user's own first message, so the fallback anchor lands ahead of genuine
unread messages rather than at the room's tail. In an unbridged room the
fallback usually lands on the user's own last message or the true tail and
the recount yields zero.

Bridged rooms had a *second*, unrelated fault with the same symptom — a durable
badge on every fresh load — that this guard does not address and should not be
mistaken for: the read receipt itself named the wrong event, because clients
derive their read position from axon's `origin_ts` display order while a receipt
is interpreted in stream order. There the count was correct and the input was
wrong. See ADR 0089.

The watcher reacts to **every** notable update regardless of its `reasons`
bitflag. `RoomInfoNotableUpdateReasons` has no dedicated "notification count
changed" bit — the closest candidates (`RECENCY_STAMP`, `LATEST_EVENT`,
`READ_RECEIPT`) are not documented as exhaustive triggers for a count change,
and the bitflags include a `NONE` sentinel described upstream as a temporary
hack. Filtering on specific reasons would be a bet on an implementation
detail; reacting to every update and dedup-ing on the actual value diff
(`capture_unread_counts`'s in-memory `HashMap<OwnedRoomId, (u64, u64)>`) is
correct regardless of how upstream's reason bits evolve. *(Amended by issue
#1310: the cache now holds all three counts, `UnreadCountsSnapshot`, and
dedups on all three.)*

A lagged broadcast receiver is not specially recovered: the watcher always
re-derives the *current* value from `Room::num_unread_notifications()` and
`Room::num_unread_mentions()`
rather than diffing the missed notification, so a dropped update for a room
self-heals the next time anything about that room changes. A periodic
re-sweep (`UNREAD_COUNTS_RESWEEP`, every 5 minutes) is a backstop against a
room going quiet immediately after a lag.

### Storage: one row per `(account_id, room_id)`, looked up by primary key

`room_unread_counts(account_id, room_id, notification_count, highlight_count,
updated_at)`, upserted via `Store::upsert_room_unread_counts`. `list_rooms`
reads it via two more correlated sub-selects, in the same style as the four
existing display-field sub-selects (`name`/`topic`/`avatar_url`/
`canonical_alias`) — a single-row PK lookup, not an aggregate.

*(Amended by issue #1310.)* The row also carries `unread_message_count`
(migration `20261130120000`), matrix-sdk's `Room::num_unread_messages()`:
messages from others after the read receipt, counted whatever the push rules
say. A muted room keeps `notification_count` at `0`, so this is the only signal
that it has new messages. It shares the unmatched-receipt hold: a rise in it
alone keeps the cached value rather than holding the whole capture, so a
falling badge count still lands.

This directly **supersedes one sentence of ADR 0055**: that ADR deferred
member/unread counts from the Tier 1 `RoomDto` projection as "the expensive
case," reasoning that list latency should not scale with the priciest field.
That concern was about an aggregate query computed at read time (e.g.
`COUNT(*)` over events since a read marker); a stored scalar looked up by
primary key has the same cost profile as the fields ADR 0055 already put in
Tier 1. The rest of ADR 0055 (the Tier 1/Tier 2 split, `is_direct`/
`room_type`/`tags` reasoning) is unaffected.

### Wire delivery

- `RoomDto.notification_count` / `RoomDto.highlight_count` (`i64`, always
  present, `0` until the watcher has captured a value) — what a fresh
  `GET /v1/rooms` load returns.
- `unread_counts.changed` on `/v1/ws` (`UnreadCountsFrame` →
  `UnreadCountsFramePayload`) — live updates to an already-connected client,
  following the `SenderTrustFrame`/`sender_trust.violation` pattern exactly.
  Not built on ADR 0056's ephemeral passthrough (see Context).
- *(Amended by issue #1310.)* `RoomDto.unread_message_count` (`i64`) and the
  same field on the `unread_counts.changed` payload. This server always sends
  it, but the schema marks it optional because an older server omits it. A
  capture that moves only this count publishes a frame but is not a push
  observation: push routing reads only the badge pair, which has not changed.

## Consequences

- A fresh or reloaded client can show a real unread count immediately,
  without waiting to observe a live event in-session — the literal
  acceptance criterion in issue #313.
- Axon gains no new read-position source of truth: matrix-sdk remains
  authoritative for the local unread counters, and the existing read-receipt
  round trip (ADR 0067) is what clears the count.
- Web-client consumption (rendering these fields, retiring the live-only
  counter) is deferred to a follow-up PR.
- *(Amended by ADR 0090.)* The prune above keys on `client.joined_rooms()`, which
  cannot see a room the homeserver has stopped serving or a room that has been
  tombstoned — both stay "joined" locally, and their rows freeze at whatever the
  watcher last wrote. Those rooms are pinned to zero instead.
