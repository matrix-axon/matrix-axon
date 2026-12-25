# ADR 0089 — Read receipts name an event in arrival order, chosen by the client

## Context

Before this ADR, Axon sorted reads by `origin_ts`: `room_timeline` paged
`ORDER BY origin_ts DESC, id DESC`, the pagination cursor is `(origin_ts, id)`,
and `list_rooms` derives `last_activity_ts`/`last_event_id` from
`MAX(origin_ts)`. Clients inherit that order — the web client reverses a
timeline page and treats its last element as "the newest event I have shown the
user", which is what it passes to `POST …/rooms/{room_id}/read` (ADR 0067).

A Matrix read receipt is not interpreted that way. It names one event, and the
homeserver clears exactly the events that precede that event **in stream
order**; matrix-sdk's client-side unread counter (ADR 0070) does the same
against its own event-cache chunk. Display order and stream order normally
agree, so this went unnoticed.

They disagree whenever a homeserver delivers an event whose `origin_server_ts`
predates events we already hold. A mautrix bridge does exactly that on every
portal creation: it creates the room, emits its own state (`m.room.create`,
membership, name, avatar, `m.bridge`, `uk.half-shot.bridge`), and then backfills
the pre-existing conversation carrying its *real*, older timestamps.

Observed in a LinkedIn portal (`!cmq_HNozYgWPTPorDDOazOGNzUe-oRH1GEt76Fha44c`),
which is what prompted this ADR:

| event | `origin_ts` | Synapse `stream_ordering` | axon row `id` |
|---|---|---|---|
| `m.room.create` | 1785928306622 | 2747050 | 1871406 |
| `uk.half-shot.bridge` | 1785928309453 | 2747068 | 1871424 |
| **`m.room.message`** | **1785928304987** | **2747070** | **1871426** |

The only message in the room is *oldest* by `origin_ts` and *newest* by both
Synapse's stream order and axon's own ingest order — its timestamp is 1.6 s
before the room it lives in was created. The client therefore marked the room
read at `uk.half-shot.bridge` (stream 2747068), which does not cover the message
at 2747070. Consequences:

- matrix-sdk counted 1 unread notification — **correctly**, given that receipt —
  so `room_unread_counts` held 1 and every fresh client load showed a badge.
- Re-reading the room could never fix it. Both the client's receipt floor and
  its cross-device read marker advance forward-only *by `origin_ts`*, and the
  message's `origin_ts` is below the floor already sent, so no later read could
  ever name it.
- The room read as unread in Element too, since the receipt on the homeserver
  genuinely did not cover the newest event.

This is not the phantom-count case ADR 0070 already guards against. There is no
unmatched receipt and no fallback anchor: the receipt matched, and the count
derived from it was right. The receipt named the wrong event.

## Decision

Expose each event's **arrival order** on the wire and let the client name its own
receipt target. `EventDto.arrival_order` (`i64`, always present, on timeline
reads *and* `/v1/ws` frames alike) is the event's `events.id` — the monotonic
sequence in which this account ingested events. A client marking a room read
names the event with the greatest `arrival_order` **among the events it has
displayed**, and `POST …/rooms/{room_id}/read` sends that id to the homeserver
verbatim.

Two consequences worth stating plainly, because both were violated by the first
attempt at this:

- **Receipts use arrival order.** A client must
  keep its forward-only receipt floor on `arrival_order` too, or the message it
  most needs to acknowledge — a backfilled one, stamped below the floor — can
  never be named.
- **Only the client knows what it displayed.** Nothing else does, so nothing else
  may choose the target.

### Rejected: resolving the target server-side

The first implementation of this ADR resolved the target inside
`SdkGateway::send_read_receipt`: it took the last event of the room's matrix-sdk
event-cache chunk (the stream ordering) and substituted it for the client's event
whenever it had arrived later (`id`) *and* sorted at or before it in display
order (`origin_ts`), the second condition standing in for "the client displayed
it".

That inference is unsound, as review caught before merge. A client pages by
display order — the web client loads the newest 50 by `(origin_ts, id)` — so an
event stamped older than the page floor is not in the page at all, however
recently it arrived. In a room mixing backfilled history with current traffic
(one live account has a bridged room with 2018-stamped events among 2026 ones),
the chunk-latest event can sit hundreds of positions below the loaded page,
satisfy both conditions, and be substituted — acknowledging messages the client
never rendered, which is exactly the mid-history invariant the guard was
introduced to protect.

The `origin_ts`-only comparison was wrong on its own terms too: `(origin_ts, id)`
is the display sort key, so an equal-timestamp event with a higher `id` sorts
*after* the client's event in display order and therefore was not in its page
either. Bridges stamp bursts within a single millisecond, so those ties are
common rather than exotic.

The general lesson, and the reason the resolution moved to the client: **the
server cannot prove what a client displayed.** Any server-side rule for that is a
guess about page size, page count, and scroll state, and a wrong guess silently
marks unread messages read. Making the client name the event removes the question
instead of answering it badly — the client can only ever name an event it holds.

Passing the client's *window* to the server (an explicit oldest-displayed bound
alongside the newest) was considered and rejected as the more complicated way to
reach the same place: it keeps a resolver, an inference, and a fallback path on
the server, for no capability the client doesn't already have once it can see
arrival order.

### Display order and read positions

The default room timeline uses `(origin_ts, id)`.
Issue #133 adds portal history placement via `display_order=true`.
When Axon has the creation event and a bridge announcement in the room, events stamped before creation follow the portal setup.
For each spelling (`m.bridge` and `uk.half-shot.bridge`), Axon looks for its first announcement at or within five minutes after room creation.
The latest of those qualifying announcements ends setup.
If local history only holds later announcements, the room keeps timestamp order.
Backward cursors pin the boundary, and clients should restart a forward walk if the response's `portal_history` changes.
Each part of the timeline orders events by their timestamps with `arrival_order` breaking ties.
Date jumps can seek to an imported event's actual date, and `from_ts` starts a display-ordered page at the first event at or after a calendar timestamp.
An event-ID anchor lets clients page forward across the setup boundary.
The room list and thread summaries use original activity timestamps.

- **The cross-device read marker** (`read_markers` device state, ADR 0048) stays
  on `origin_ts`. It is a display-order artifact — where to draw the "new
  messages" line — not a Matrix receipt, and no unread count derives from it.
- **No new read-position model.** ADR 0070's rule holds: matrix-sdk stays
  authoritative for unread semantics. This ADR corrects the input we hand it. An
  earlier proposal to *clamp* the SDK's count against axon's own rows was
  rejected once telemetry came back — the count was correct, and clamping would
  have hidden a genuinely unread message.

## Consequences

- A bridge portal's backfilled conversation is acknowledged on the first read,
  in axon and in every other Matrix client reading the same receipt — once a
  client sends the right event id. The server change alone fixes nothing; the
  client work is the other half and ships alongside it.
- `Store::upsert_event` now returns the row's arrival order, so the live-event
  path can carry it. The insert already used `INSERT … RETURNING` to feed the
  search outbox atomically; it now also selects that id out. A duplicate
  delivery, which returns no row, costs one extra indexed read to report the
  existing position rather than none.
- Every client that marks rooms read must adopt `arrival_order`. Until it does,
  its receipts keep landing on the display-newest event, i.e. today's behavior —
  wrong for bridged rooms, but no worse than before.
- The server no longer reasons about read positions at all: `POST …/read` is a
  pass-through again. The route's failure logging (added alongside this ADR)
  stays, because a receipt that never lands is otherwise invisible and presents
  as a room that will not stop showing unread.

## Amendment — folded redactions are receipt candidates (2026-11-25, #1273)

A redaction folded onto a displayed event can be a receipt target too.
Timeline reads strip bare `m.room.redaction` events and report each one on the event it redacted (`redaction_event_id`), so until this amendment no client could name a redaction.
Usually that does not matter, because default push rules do not count redactions.
A room rule set to notify on every event does count them, and there a redaction that is the room's newest event pins the homeserver's notification count for good.
Unlike #337, the receipt already reached the redacted message there, and stopped one event short.

`EventDto.redaction_arrival_order` carries the arrival order of `redaction_event_id`.
When an event was redacted more than once, the read reports the redaction that arrived last, so a single receipt covers all of them.

The redaction's own content is visible on the row it redacted, but its position is not that row's.
A redaction usually arrives well after its message, and naming it acknowledges everything that arrived in between.
So a displayed target is necessary and not sufficient: a client names a folded redaction only where it could name any event at that arrival position.
The web client treats it like the read-thread extension of ADR 0096: never while anything in the room is unread or unknown, and only below the first unread reply from another thread.
The TUI has no thread bound, and applies the same rule to a folded redaction as to a displayed live event at the live end.

The rule is still the client's to apply, and the server still sends the id it is given unchanged.
The server now supplies one more fact, as it already does with `arrival_order`.
It still does not infer what the client displayed.

Not covered: a redaction whose target is not loaded, other folded relations (edits, reactions, and redactions of those), and redactions of thread replies, which the room view does not display.
These are recorded in #1273.

## Amendment — backfilled events are placed before newer ones (2026-12-23, #1612)

This ADR took `events.id` for arrival order on the assumption that Axon stores events in the homeserver's stream order.
Live sync does.
History backfill (ADR 0043) and the pages that fill a limited sync's hole (ADR 0140) store older events later, so their ids rank above the newer messages Axon already held.
In a room just joined, the greatest `arrival_order` on screen was then a room-creation event.
The receipt named it, the homeserver went on counting the message, and the badge came back until something newer arrived.

`events.arrival_order` now holds a backfilled event's position, and `EventDto.arrival_order` is that position, or `events.id` when the column is null.
A backward page runs newest first, so each event on it takes a position just below the lowest one already passed: `id - 1` below an event at its own id, and the same position as an event that backfill placed.
The order comes from the homeserver's page, not from `origin_ts`, because another server's clock can run ahead of the message that follows it.
Two cases have no such event on the page:

- **A page resumed from a saved token** starts from the position the previous page reached, which is saved with the token. The first page of a gap row starts from the batch its limited sync returned. A token saved before positions were starts below everything stored in the room.
- **A page from the live end** can hold events that live sync has not delivered yet, ahead of the first stored one. They are stored oldest first and keep their own ids, as if live sync had delivered them. Live sync can store one of them while the page is being written, so the page's older events are checked afterwards and moved below it.

Consequences:

- **No client changes.** The values stay on the scale of `events.id`, so positions a client has saved, such as a thread's `arrival_through` (ADR 0096), still compare. They are never negative, because clients use -1 for "no position".
- **Positions are no longer unique.** A run of backfilled events shares one. Clients name the last of them in display order, which is not always the newest, and do not move a receipt on to another event at the same position. A receipt can then stop short within the run, but only where no live event is displayed, since any live event ranks above it (#1619).
- **`events.id` is still the row key and the cursor tiebreak.** Only arrival order moved.
- **Rows stored before the column existed keep their ids**, since nothing recorded which of them were backfilled. A room already stuck clears when a newer event is read.
- **One gap remains on a page from the live end.** If live sync skips an event that the page holds, and stores a newer one that the page does not hold before the page is written, the skipped event ranks above it. A crash between writing such a page and checking it has the same effect.
- **Rolling back past this change and upgrading again** can leave a walk with a newer token and an older saved position, because the older server moves only the token. Events from that walk can then rank above ones that are newer than them. Nothing detects this.
- **Live events stored out of order (#505) are unaffected**, and so is a late event that is never displayed (#886).

Rejected: giving backfilled events negative positions, as Synapse's own stream order does.
Released clients would never send a receipt for a room whose displayed events were all backfilled.

## Amendment — clearing a room unopened (2026-12-25, ADR 0153)

`POST /v1/rooms/read` marks rooms read that the user asked to clear without opening them, and there the server chooses the event.
The rule above rests on respecting what the client displayed, and that request displays nothing.
`POST …/rooms/{room_id}/read` is unchanged.
See [ADR 0153](0153-mark-rooms-read-without-opening-them.md).
