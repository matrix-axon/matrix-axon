# ADR 0153 — Mark rooms read without opening them

**Status** — Accepted.
Amends [ADR 0089](0089-read-receipt-target-resolution.md) for one case.
Fixes the server half of [issue 105](https://github.com/matrix-axon/matrix-axon/issues/105).

## Context

The web client is getting a button that clears the unread state of every room its Unread filter shows.
Settings already has **Mark all as read**, and it does not last.
It writes Axon's own read markers and zeroes the badges locally, but sends no Matrix read receipt.
Unread counts come from receipts (ADR 0070), so the next room-list read brings every badge back.

A receipt needs an event to name, and ADR 0089 makes the client choose it: the greatest `arrival_order` among the events it displayed.
Here the client displayed nothing.
What it does hold is `RoomDto.last_event_id`, which is the newest message by `origin_ts`.
That is not always the last event to arrive.
A bridge can deliver a message stamped older than the room, and in a room set to All messages a topic change counts as unread but is never the last message.
A receipt on `last_event_id` leaves such a room unread.
Reading one timeline page per room would give a better answer, at the cost of a read and a write per room from a phone that may be suspended halfway.

## Decision

`POST /v1/rooms/read` takes up to 100 `{account_id, room_id}` pairs and marks each room read.
**The server chooses the event.**

ADR 0089 rejected a server-side choice because the server cannot know what the client displayed, and a wrong guess marks unseen messages read.
That reasoning does not apply here.
The user asked for the room to be cleared whatever is in it, so there is no displayed set to respect.
ADR 0089 still governs `POST …/rooms/{room_id}/read`, which sends the client's event unchanged.

### The target

The target is the newest event in matrix-sdk's in-memory event cache for the room.
The SDK computes its unread counts over the same events in the same order, so nothing is left after the receipt to count.
This also covers kinds of event that no client displays, such as the topic change above.

If the SDK holds no events for the room, the target is the last arrival among the 200 newest events Axon stored.
The window keeps that read on an existing index.
It misses an event that arrived last but is stamped older than all 200, and the receipt then stops short.

If the SDK's event cache cannot be read, the room fails with `internal` instead of using that fallback.
The unread count may cover events newer than the ones Axon stored, and a receipt on an older event would report the room read while its badge stays.
A room with no event anywhere to name fails with `no_events`, because the account is in the room and `not_found` would say otherwise.

The receipts are the ones ADR 0067 sends: the public `m.read` and the private `m.fully_read`, on the same event.
Other people in the room see that it was read, as they do when the user opens it.

### The batch

- At most eight receipts are on the wire at once, so clearing a hundred rooms does not reach the homeserver as one burst.
- The whole request stops after 30 seconds. Rooms not finished by then report `gateway_timeout`, and their receipt may still have landed.
- A receipt that times out counts against the homeserver's gate (ADR 0122), as a single one does.
  No room starts in the last ten seconds, because a shorter wait would say little about the homeserver.
- Each room succeeds or fails on its own. The response is `200` with one result per room, in request order.
- The work runs in its own task, so it finishes if the client disconnects.

### What the client must do

- Send only rooms the user asked to clear, from a room list that is up to date.
  A list restored from cache can show one unread message where there are now ten, and all ten would be marked read.
- Ask for confirmation by default. A receipt cannot be taken back.
  A client may let the user turn the question off for the rooms on screen, if they can turn it on again.
  Marking every room read, as Settings does, always asks.
- Put a badge back when its room's result is an error.

A message that arrives between the user's request and the receipt is marked read with the rest.
Closing that would mean naming, per room, the last event the client knew of.
The room list cannot do that reliably, as described above.

## Alternatives rejected

**Make `event_id` optional on `POST …/rooms/{room_id}/read`.**
The smaller change, but it leaves the client to send one request per room, and a client that forgets the field would silently get the behavior ADR 0089 forbids.

**Expose the room's last arrival on `RoomDto`, and let the client name it.**
The client would still send one request per room.
It would also name an event chosen by Axon's arrival order, which can disagree with the SDK's (#506).

**Send private receipts (`m.read.private`).**
Clearing rooms unopened does tell people their messages were read.
But every other receipt Axon sends is public, and a private one here would be a surprise in the other direction.
That should be one setting for all receipts, not a property of this button.

## Consequences

- The clear is durable, and reaches the user's other Axon devices and other Matrix clients through the homeserver.
- The endpoint is additive.
- Rooms that Axon shows as read although the homeserver counts unread messages in them (#1313) are not affected: a client has no reason to send them.
- Each cleared room costs a room-read push per Android device, as ADR 0129 already accepts.

## Amendment: one room from its menu

The web client's room menu has **Mark read**, which sends that one room to `POST /v1/rooms/read`.
It does not ask first: the user picked the action on the room they meant.
It sends the room whether or not it looks unread, because the client does not know all of a room's unread threads.
The receipt is unthreaded, so it covers them on the homeserver.
The client reads the room's thread list first, then sends the room, then moves its own thread markers to each listed thread's latest reply.
That order means the receipt covers every reply whose marker moves.
The receipt waits at most five seconds for the list; without it, the room is still sent and the user is told that threads may still look unread.
The bulk paths still clear only the threads the client already lists.

## Amendment: rooms whose only unread is a thread

A room's counts can be zero while the client still lists an unread thread in it, for example after the user posted in the room without opening the thread (#1671).
**Mark all as read** in Settings sends such a room too.
The button above the room list does not, whether it covers the **Unread** filter or a name search.
It picks rooms by their counts, as their rows do: a room whose only unread is a thread has no badge or dot there, so the button would clear something its row does not show.

*(Amended by issue #1766.)* Such a row now has the activity dot, so the **Unread** filter shows the room and the button clears it.
The rule is the same as before: the filter and the button pick rooms as their rows do.
The client can show this only for the threads it already lists (#326).
