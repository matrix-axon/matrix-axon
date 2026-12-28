# ADR 0155 — Polls

**Status:** Proposed.
Builds on the relation handling of milestone 8, [ADR 0113](0113-remote-push-for-suspended-mobile-clients.md) and [ADR 0145](0145-notification-settings-for-rooms-and-threads.md).

## Context

Axon stores and decrypts poll events, but neither client shows them.
The web client hides them as unsupported events without a body, and the TUI shows them only with `show_state_events` on.
A poll still raises the room's unread message count, because matrix-sdk counts poll starts and ends as unread.
So a poll can leave an unread mark with nothing on screen to explain it.
Polls also have no `content.body`, so search, room previews and mobile push skip them.

### Polls are accepted, but not in the specification

[MSC3381](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/3381-polls.md) defines polls and was merged in December 2023.
[MSC3930](https://github.com/matrix-org/matrix-spec-proposals/pull/3930) defines their push rules and was merged in August 2023.
As of 2026-12-27, both are labelled `blocked` and `spec-pr-missing`, and the published client-server specification does not mention `m.poll`.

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

The rules live in one pure function in the server:

- Only a sender's latest response counts, by `origin_server_ts`, with the store `id` breaking ties.
  This holds even if that response is invalid.
- A response naming an unknown answer is spoiled: the sender has no vote.
- Selections are cut to `max_selections`, and repeats count once.
  An empty selection withdraws the vote.
- A redacted response is ignored, so the sender's previous one counts again.
- Responses after the closing time are ignored.
- The closing time is the `origin_server_ts` of the first valid end event.
  An end is valid if it is not redacted and its sender started the poll or has the power to redact other people's messages.
- Answers after the twentieth are dropped.

The query picks each sender's latest response before any cap applies.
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
- `undecryptable_count` (section 5).

An end row describes the poll it points at.
A client shows the row only if it is that poll's `end_event_id`, which hides ends from people not allowed to close it.

`GET /v1/accounts/{account_id}/events/{event_id}/poll` returns the same object, plus who voted for each answer.
Voter lists stay off the timeline so that a busy poll does not grow every page that contains it.

Timeline reads fill `poll` with one extra query per page, and only when the page has a poll row.
`TIMELINE_SELECT` does not get another lateral join, since nearly every row would pay for it and get nothing.

Response rows are dropped from the timeline, room previews and the search index, as reactions are.
The exclusion is repeated in each of those queries today, so they change together.

**Text.** The poll's fallback text is stored as `decrypted_body_text` for start and end rows, at ingestion and at re-decryption.
A migration fills it for existing rows and queues them in `search_outbox`.
Search and reply quotes then work, and a web client that predates polls shows the question and answers as text.
Room previews also need the start type added to their `m.room.message` filter.
The edit query reads `m.new_content.body`, which an edited poll lacks, so it has to read the poll text too or an edited poll keeps its old text.

### 4. Hidden results

While a poll with hidden results is open, the server leaves out the count per answer and the voter lists.
`voter_count` and `my_answers` are still sent.
No Axon client can then show the results early by mistake.

This is not a secrecy boundary.
The votes are ordinary room events, and the live stream and `GET …/events/{event_id}` still return them.

Voter lists are returned only for polls with open results, including after closing.
Votes in Matrix are never anonymous, so clients say so next to the voting controls of a hidden-results poll.

### 5. Incomplete counts

An undecryptable response cannot be told apart from another event that refers to the poll.
`undecryptable_count` is the number of undecryptable events with an `m.reference` relation to it, and clients show that the results may be incomplete.
`relates_to` is empty on those rows, so this reads the relation from `raw_event` and needs a partial index of its own.
Such an event stays in the timeline as an undecryptable message until its key arrives.

Votes can also be missing because Axon never received them.
ADR 0140 already fills gaps left by limited syncs.
Asking the homeserver for a poll's relations is left for later, if gaps show up in practice.

### 6. Live updates

A new `poll.changed` frame names the account, the room and the poll's start event.
It carries no counts, and clients that show the poll read it again, coalescing bursts.
Existing clients ignore unknown frame types.

The server sends it when a response or end is stored, decrypted later, or redacted, and when the start is edited.
A client folding raw vote frames itself would have to repeat section 2, and would miss late decryption and redaction.

### 7. Sending

Three endpoints under `/v1/accounts/{account_id}/rooms/{room_id}`:

| Endpoint                       | Body                                                                                    |
| ------------------------------ | --------------------------------------------------------------------------------------- |
| `POST /polls`                  | question, 2–20 answers, `kind`, `max_selections`, optional `thread_root` and `reply_to` |
| `POST /polls/{event_id}/votes` | `answer_ids`; an empty list withdraws the vote                                          |
| `POST /polls/{event_id}/end`   | none                                                                                    |

- All three take an optional `txn_id` and use the message send receipts, so a retry does not post twice.
- The server generates answer IDs.
- A vote on a poll Axon knows is closed is a `409`. An unknown answer, or more than `max_selections`, is a `400`.
  A vote that crosses with the end event is accepted and then ignored by the rules above.
- Ending a poll without permission is a `403`.
- The end event carries a text summary, as the MSC requires.

`GET /v1/capabilities` gains `polls`, which clients check before offering to create, vote or end.

### 8. Notifications

A poll start becomes eligible for mobile push (ADR 0113), with the question as its text.
Whether it notifies is still the push rules' decision (ADR 0145), and Axon adds no rule of its own.
Votes never notify.

Synapse serves the poll rules only with this setting, which is off by default:

```yaml
experimental_features:
  msc3381_polls_enabled: true
```

Without it, a poll notifies only where a broader rule matches, such as a room set to All messages.
`docs/server-admin.md` will say so.

## Order of work

Each step is its own PR, and server steps land first.

1. Server: read (sections 2 to 6).
2. Server: send (section 7).
3. Web: show polls, vote, and show the closing row, in rooms and threads.
4. Web: create from a composer dialog or `/poll`, and end.
5. TUI: show, vote, end, and create with `/poll`.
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
  If a moderator closes someone else's poll and is later demoted, the poll shows as open again.
  Redactions avoid this by recording proof, which seems more than a poll needs.
- The first version cannot edit polls or list a room's past polls.
  Edits made in other clients are shown.
