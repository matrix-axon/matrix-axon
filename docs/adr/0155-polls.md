# ADR 0155 — Polls

**Status:** Accepted ([PR 1693](https://github.com/matrix-axon/matrix-axon/pull/1693)).
Tracked in [issue 1711](https://github.com/matrix-axon/matrix-axon/issues/1711).
Builds on the relation handling of milestone 8, [ADR 0113](0113-remote-push-for-suspended-mobile-clients.md) and [ADR 0145](0145-notification-settings-for-rooms-and-threads.md).

## Context

Axon stores and decrypts poll events, but neither client shows a poll.
The web client hides events without a body, which covers poll starts and votes, and the TUI shows them only with `show_state_events` on.
A poll still raises the room's unread message count, because matrix-sdk counts poll starts and ends as unread.
So a poll can leave an unread mark with nothing on screen to explain it.
Poll starts also have no `content.body`, so search, room previews and mobile push skip them.
Ends sent by Element Web do have one, so Axon already stores, indexes and shows their text, whoever sent them.

### Polls are accepted, but not in the specification

[MSC3381](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/3381-polls.md) defines polls and was merged in December 2023.
[MSC3930](https://github.com/matrix-org/matrix-spec-proposals/pull/3930) defines their push rules and was merged in August 2023.
As of 2026-12-27, both are labeled `blocked` and `spec-pr-missing`, and the published client-server specification does not mention `m.poll`.

They wait on extensible events ([MSC1767](https://github.com/matrix-org/matrix-spec-proposals/pull/1767)), which no room version supports yet.
MSC3381 allows the stable `m.poll.*` types only in such a room version, and tells clients to use `org.matrix.msc3381.poll.*` everywhere else.
Element Web sends the unstable types.

The two forms differ in more than their prefix:

|            | Unstable                                   | Stable                                   |
| ---------- | ------------------------------------------ | ---------------------------------------- |
| Text       | `org.matrix.msc1767.text`, a string        | `m.text`, an array of `{body, mimetype}` |
| Poll block | `org.matrix.msc3381.poll.start`            | `m.poll`                                 |
| Answer ID  | `id`                                       | `m.id`                                   |
| Vote       | `org.matrix.msc3381.poll.response.answers` | `m.selections`                           |

### How a poll works

A poll is a start event, any number of response events, and at most one valid end event.
Responses and ends point at the start with an `m.reference` relation.
The homeserver does not count votes, so whoever displays the poll has to apply the MSC's rules to every response.

## Decision

### 1. Send the unstable form, read both

Axon sends `org.matrix.msc3381.poll.*` in every room.
It reads both forms and gives clients one shape, so no client handles either wire format.
An unknown or missing `kind` means the results are hidden until the poll closes, as the MSC says.
The reader also accepts `m.poll.disclosed` and `m.poll.undisclosed`, the stable names matrix-js-sdk defines, which differ from the MSC's.

### 2. The server counts the votes

The rules live in one place in the server and apply in this order:

1. Only responses and ends in the start's own room are considered, as with edits and reactions.
2. The poll closes at the `origin_server_ts` of the first valid end event.
   An end is valid if it is not redacted and its sender started the poll or has the power, in that room, to redact other people's messages.
3. Redacted responses, and responses later than the closing time, are dropped as if never sent.
4. Of what is left, each sender's latest response is picked, by `origin_server_ts`, with the store `id` breaking ties.
5. Only then is that response checked.
   One naming an unknown answer is spoiled: the sender has no vote, and their earlier responses do not come back.
   Selections are cut to `max_selections`, and repeats count once.
   An empty selection withdraws the vote.

Step 3 has to come before step 4: someone who voted in time and again after the close keeps the first vote.
Answers after the twentieth are dropped from the poll, so a vote for one is spoiled.

**Edited polls.** The question, answers and `max_selections` come from the start's latest valid edit, as in Element Web, and every vote is counted against them.
A vote for an answer the edit removed is spoiled, and a vote for an ID the edit reused counts for the new text.
The MSC accepts that risk.

An edit counts only if its `m.new_content` is a well-formed poll start, with a question and at least one answer.
Otherwise an edit holding only text would leave the poll without answers and spoil every vote.
`latest_edit_lateral` and `is_valid_edit` apply this test, so the row's text and its `poll` come from the same edit.

`kind` is the exception to using the latest edit: once the original start or any edit that counts is undisclosed, the poll stays undisclosed.
This includes an edit that was later redacted, if Axon still holds its content.
Otherwise a creator could switch a poll to undisclosed, collect votes, and switch it back to reveal who cast them.

Any cap on the number of responses applies after step 4.
Reading a capped list of raw responses would let one person's repeated votes push out someone else's.

Two existing pieces look reusable and are not:

- `redaction_with_current_authority` also accepts a sender on the same homeserver as the target.
  That is right for redactions and wrong here: it would let anyone on the creator's server close the poll.
- ruma's poll content types refuse a start event with more than 20 answers, where the MSC says to truncate.
  Axon's reader is its own, and its tests compare it with ruma's `compile_unstable_poll_results` on polls both accept.

### 3. Reading

`EventDto` gains an optional `poll` object, on start and end rows:

- the start event's ID, question, answers, `kind` and `max_selections`;
- `my_answers`, the account's own current vote;
- `voter_count`, and a count per answer;
- `closed_at` and `end_event_id`, once closed;
- `thread_root`, if the start is in a thread;
- `undecryptable_count` (section 5).

An end row describes the poll it points at.
A client shows the row only if it is that poll's `end_event_id`, which hides ends from people not allowed to close it.

`GET /v1/accounts/{account_id}/events/{event_id}/poll` returns the same object, plus who voted for each answer where section 4 allows it.
Voter lists stay off the timeline so that a busy poll does not grow every page that contains it.

Timeline reads fill `poll` with one extra query per page, and only when the page has a poll row.
`TIMELINE_SELECT` does not get another lateral join, since nearly every row would pay for it and get nothing.

Response rows are dropped from the timeline, room previews and the search index, as reactions are.
The exclusion is repeated in each of those queries today, so they change together.

**Redacted polls.** Once the start is redacted, no row has a `poll` object, neither the start's nor any end's.
The poll endpoint, votes and ends return `404`.
The redaction masking in `TIMELINE_SELECT` covers only `content` and `decrypted_body_text`, so the poll query checks for the redaction itself.
An end row also has no `poll` if its start is missing or not decrypted, and clients hide it.

**Threads.** A poll's closing row belongs where the poll is.
An end event has only its `m.reference` to the start, and the specification places such an event by following its relation, so the end of a threaded poll is in that thread.

- `thread_timeline` selects only `m.thread` members today.
  It gains the end rows whose start is a member of the thread, under the same cursor, read through a partial index on end rows.
- The room timeline still returns those rows, as it does thread members.
  Clients use `poll.thread_root` to keep them out of the main view.
- The end does not count toward a thread's `reply_count` or latest reply.

**Text.** The poll's fallback text is stored as `decrypted_body_text` for start rows, at ingestion and at re-decryption.
Search and reply quotes then work, and a web client that predates polls shows the question and answers as text.
Room previews also need the start type added to their `m.room.message` filter.
The edit query reads `m.new_content.body`, which an edited poll lacks, so it has to read the poll text too or an edited poll keeps its old text.

A migration fills the text for existing start rows and queues them in `search_outbox`.
It also updates `room_summaries` for their rooms, or a room whose latest activity is an old poll would keep its old place in the list.

End rows get no stored text, even when the event has a `body`.
Any member can send an end event saying anything, such as a false winner, and whether it is valid depends on the start and the power levels, which may not be known at ingestion and can change later.
Stored text reaches search, reply quotes, room activity and older clients without that check.
So the server never derives a body from either end type, when it writes or when it reads:

- `body_text` takes the event type and returns nothing for an end.
  That covers ingestion, re-decryption and linked events read from the homeserver.
- Edits of an end are ignored, since an edit can carry a new text.
  `latest_edit_lateral` skips end events, which covers the timeline, search and stored linked events, and `is_valid_edit` in `linked_event.rs` does the same.
- The migration clears the text already stored, queues those rows in `search_outbox` and recomputes `room_summaries` for their rooms.

Clients word the closing row, and any quote, link card or pinned preview of it, from `poll`.
They never fall back to the event's `content` for text, and they ignore live edits of an end.
Ends are therefore not searchable and do not move a room up the list.

A client that predates polls hides the closing row, including the Element Web ones it shows today.
The raw `content` is still in the response, though, so such a client can show an end's text where it reads `content` itself.
Two places do: the web client's pinned-message preview, and the TUI when an edit arrives live while `show_state_events` is on.
Steps 3 and 5 fix them.

### 4. Hidden results

While an undisclosed poll is open, the server leaves out the count per answer and the voter lists.
`voter_count` and `my_answers` are still sent.
No Axon client can then show the results early by mistake.

This is not a secrecy boundary.
The votes are ordinary room events, and the live stream and `GET …/events/{event_id}` still return them.

Voter lists depend on the poll's kind, not on whether it has closed.
A disclosed poll returns them before and after it closes, and an undisclosed poll never does.
Votes in Matrix are never anonymous, so clients say so next to the voting controls of an undisclosed poll.

### 5. Incomplete counts

An undecryptable response cannot be told apart from another event that refers to the poll.
`undecryptable_count` is the number of undecryptable events with an `m.reference` relation to it, and clients show that the results may be incomplete.
It leaves out events that are redacted or later than the closing time, since section 2 would drop them whatever they turn out to be.
`relates_to` is empty on those rows, so this reads the relation from `raw_event` and needs a partial index of its own.
Such an event stays in the timeline as an undecryptable message until its key arrives.

Votes can also be missing because Axon never received them.
ADR 0140 already fills gaps left by limited syncs.
Asking the homeserver for a poll's relations is left for later, if gaps show up in practice.

### 6. Live updates

A new `poll.changed` frame names the account, the room and the poll's start event.
It carries no counts, and clients that show the poll read it again, coalescing bursts.
Existing clients ignore unknown frame types.

The server sends it when:

- a response or end is stored, decrypted later, or redacted;
- the start, or an edit of it, is stored, decrypted later or redacted;
- an undecryptable event with an `m.reference` to a known poll is stored, redacted, or later decrypted into anything at all, since each can change `undecryptable_count`;
- the room's power levels or creation event are stored, once for each poll in the room that has an end from someone other than its creator, since that end may become valid or stop being valid.

A live `timeline.event` frame is built without reading the store, so it never carries `poll`.
A client that receives a new start shows its fallback text until the `poll.changed` that follows makes it read the poll.
The same frame covers a start that arrives after its votes or its end.

A closing row can arrive live when its start is not loaded, as with an old poll.
A client holding an end row therefore reads the poll named by the row's `m.reference` when the row arrives, and again on each `poll.changed` for that poll.
The row stays hidden until that read shows it is the poll's `end_event_id`, and which thread it belongs to.

A client folding raw vote frames itself would have to repeat section 2, and would miss late decryption and redaction.

### 7. Sending

Three endpoints under `/v1/accounts/{account_id}/rooms/{room_id}`:

| Endpoint                       | Body                                                                                    |
| ------------------------------ | --------------------------------------------------------------------------------------- |
| `POST /polls`                  | question, 2–20 answers, `kind`, `max_selections`, optional `thread_root` and `reply_to` |
| `POST /polls/{event_id}/votes` | `answer_ids`; an empty list withdraws the vote                                          |
| `POST /polls/{event_id}/end`   | optional `txn_id`                                                                       |

- All three take an optional `txn_id`, a UUID, so a retry does not post twice.
  They use the durable send receipts that text and stickers have ([pull request 1687](https://github.com/matrix-axon/matrix-axon/pull/1687)).
  - The receipt is checked before the poll is, so retrying a vote that succeeded just before the close returns its event ID and not a `409`.
  - A refusal releases the receipt.
    The receipts treat a `409` as an unknown outcome unless it is marked as a refusal (`reject_send`), so the closed-poll `409` is marked, and has its own error code, `poll_closed`.
  - The receipt's fingerprint is taken from the request, not from the event, whose answer IDs are new on each attempt.
- The server generates answer IDs.
- A vote on a poll Axon knows is closed is a `409`, and so is a second end.
  An unknown answer, or more than `max_selections`, is a `400`.
  A vote that crosses with the end event is accepted and then ignored by the rules above.
- Ending a poll without permission is a `403`.
- The end event carries a text summary, as the MSC requires.

`GET /v1/capabilities` gains `polls`, which clients check before offering to create, vote or end.

### 8. Notifications

Poll starts and valid ends become eligible for mobile push (ADR 0113).
A start's text is the question.
An end's text is written by Axon and names the question ("Poll ended: …"), never the event's own text or the result.
Votes never notify.

Whether a start or end notifies is still the push rules' decision (ADR 0145), and Axon adds no rule of its own.
MSC3930 has rules for both.

`consider_event` sees only the raw event, so an end needs a further check against the store, using the rule in section 2.
If the end is not valid, or the start is redacted, missing or not decrypted, nothing is pushed.

Synapse serves the poll rules only with this setting, which is off by default:

```yaml
experimental_features:
  msc3381_polls_enabled: true
```

Without it, a start or end notifies only where a broader rule matches, such as a room set to All messages.
`docs/server-admin.md` will say so.

## Order of work

Each step is its own PR, and server steps land first.

1. Server: read (sections 2 to 6).
2. Server: send (section 7).
3. Web: show polls, vote, and show the closing row, in rooms, threads and pinned messages.
4. Web: create from a composer dialog or `/poll`, and end.
5. TUI: show, vote, end, and create with `/poll`, and ignore live edits of an end.
6. Server: push (section 8).

Steps 1 to 3 are the useful minimum.
Client PRs update `docs/client-parity.md` and `docs/demo-coverage.md`.

## Alternatives rejected

**Count in each client.**
MSC3381 expects this, because it assumes a homeserver that cannot read the votes.
Axon's server already holds them decrypted, and two clients would mean two copies of the rules.

**Send the stable types.**
The MSC forbids it in every current room version, and Element Web's poll code sends and names the unstable ones.

**Wait for the specification.**
Extensible events have had no room version since they were accepted in February 2023, and polls are in use now.

**Add a poll push rule from Axon.**
It would write to the user's account data, and to every other client's behavior, to make up for a homeserver setting.

## Consequences

- The API changes are additive.
- If a room version with extensible events arrives, only the sending side changes.
- Closing authority is checked against the room's current power levels.
  If a moderator closes someone else's poll and is later demoted, the poll shows as open again, and clients are told (section 6).
  Redactions avoid this by recording proof, which seems more than a poll needs.
- An end from someone not allowed to close the poll is hidden, but it still raises the room's unread message count, because matrix-sdk counts every end.
  The homeserver may count it as a notification too.
- The first version cannot edit polls or list a room's past polls.
  Edits made in other clients are shown.
