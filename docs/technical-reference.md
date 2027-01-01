# Technical reference

How Axon is put together and the knobs the server exposes: architecture, database behavior, and configuration.
For task-oriented server setup (sign-in, tokens, push, TLS), see [server-admin.md](server-admin.md).

## Architecture overview

```
Homeserver(s)  →  Axon (single binary)  →  axon-web · axon-tui
(Synapse /         sync · crypto · store      + any client built
 Dendrite)         search · media · api         against /v1/ API
```

One Rust binary, one Postgres database, media cached to local disk.
See the [architecture section of the tech spec](mvp/tech-spec.md#architecture-overview) for detail, and the [ADRs](https://github.com/matrix-axon/matrix-axon/tree/main/docs/adr) for the reasoning behind individual decisions.

## Clients

| Client                                                                                   | Platform                                              | Status                                                                   |
| ---------------------------------------------------------------------------------------- | ----------------------------------------------------- | ------------------------------------------------------------------------ |
| [`axon-tui`](../clients/tui/README.md)                                                   | Terminal                                              | Active (MVP reference client)                                            |
| [`axon-web`](https://github.com/matrix-axon/matrix-axon/blob/main/clients/web/README.md) | Web browser (desktop + mobile)                        | Active (nearing MVP)                                                     |
| [`axon-desktop`](../clients/web/src-tauri/README.md)                                     | Linux, macOS, Windows (Tauri shell around `axon-web`) | Active ([download](https://github.com/matrix-axon/matrix-axon/releases)) |
| `axon-mobile`                                                                            | iOS + Android (the same shell)                        | Planned (ADR 0102)                                                       |

See [ADR 0031](adr/0031-client-strategy.md) for the client strategy and sequencing.

### Reaction images

Personal, current-room, and joined canonical ancestor image packs support custom emoji and sticker discovery.
The room `emoji-packs` endpoint exposes cached packs, with `usage=sticker` selecting sticker-capable entries.
The media proxy accepts current pack references before their first use as reactions.
HTML messages also retain the first 64 distinct inline image references in document order, independent of subsequent pack changes.
References come from parsed, sanitized `img` elements in HTML bodies of at most 64 KiB.
Authorization uses the same latest valid edit as the timeline, so stray replacement content, another sender's edits, and superseded edits do not authorize images.
These references authorize only the owning account while the room is not known left or banned, and an authorized redaction in the same room revokes the reference.
Redaction checks use SDK-pruned evidence or cached sender/server and current power-level authority, matching the server's existing state-repair policy.
This fallback does not reconstruct historical authorization: a later promotion can make an earlier pending redaction provable.
Proven redaction authority is persisted atomically with event ingestion in either arrival order, so later power-level changes cannot restore redacted media.
A forward migration preserves already-applied same-room redactions for every stored event type, even when the historical moderator state is no longer available.
Subsequent creation or power-level state writes retry pending authority proofs for that account and room and enqueue search refreshes atomically.
Event and authority-state writes share a transaction-scoped account/room lock, with the configured SQL lock/statement deadlines, so concurrent arrival cannot lose the proof.
The inline authorization read has a ten-second overall deadline, including pool acquisition, in addition to configured database deadlines.
Inline images use the same raster MIME restrictions as pack previews.
Historical references are repaired in the background in committed batches of at most 32 messages, using the isolated maintenance connection and a ten-second batch deadline.
The worker waits one second between batches, retries failures, and resumes pending rows after restart; identical re-deliveries can also heal pending references.
The pacing ceiling is about 32 messages per second before query and parsing time: one million pending messages therefore take at least 8.7 hours, and larger or busy databases take longer.
Until a historical row is repaired, its previous media authorization behavior applies.
Historical repair bounds each loaded content object to 128 KiB; oversized objects receive an empty projection.
Clients may send an optional shortcode with a custom reaction, or send an existing pack image through `send-sticker` as a standalone `m.sticker` event.
The `image-packs` endpoints create, edit, delete and enable packs.
See [Custom emoji discovery](custom-emoji.md) for limits, sync behavior, inheritance, managing packs, sending, and diagnostics.

Polls (MSC3381) are counted by the server, since the homeserver does not count them ([ADR 0155](adr/0155-polls.md)).
The start and end events of a poll carry a `poll` object on timeline reads, and `GET /v1/accounts/{account_id}/events/{event_id}/poll` reads one poll by its start event and adds who voted for each answer.
Votes have no timeline row of their own.
A `poll.changed` frame on the live WebSocket names a poll whose result may have changed; it carries no counts, and a client showing that poll reads it again.
A poll end never has text from its sender, because anyone in the room can send one with any wording.

`POST …/rooms/{room_id}/polls` starts a poll, `POST …/polls/{event_id}/votes` votes in one (an empty `answer_ids` withdraws the vote), and `POST …/polls/{event_id}/end` closes one.
`GET /v1/capabilities` advertises all three as `polls`.
They take the same `txn_id` as a text send, with the receipts described under [Delivery confirmation](#delivery-confirmation-for-text-stickers-and-synchronous-media).
Axon checks a vote or an end against the poll as it has it: `409` `poll_closed` once the poll has ended, `400` for an unknown answer or too many, `403` for an end by someone who neither started the poll nor can redact other people's messages, and `404` for a poll that is redacted, not decrypted or in another room.

The authenticated media download and thumbnail endpoints also resolve custom reaction images whose keys are `mxc://` URLs (MSC4027), without requiring an image pack definition.
Known left or banned rooms cannot authorize reaction image downloads.
Reaction media references must be structurally valid MXC URIs of at most 2,048 bytes; malformed and oversized keys do not authorize a fetch.
Reaction tallies also expose an optional `shortcode` from the original reaction content (`shortcode`, then `com.beeper.reaction.shortcode`).
Only custom MXC reactions with nonblank names of at most 100 UTF-8 bytes qualify.
C0 and C1 control characters are rejected, and surrounding whitespace is trimmed with an explicit ECMAScript-compatible character set; these rules do not depend on the database locale.
The oldest valid name by `(origin_ts, event_id)` among the existing capped, deduplicated reaction representatives wins; redaction removes that representative from consideration.
Each sender/key pair keeps its smallest-event-ID representative; a name on another duplicate is ignored until that representative is removed.
Names are omitted when unavailable, so clients should retain a generic fallback and render supplied names as untrusted text.
Safe PNG, JPEG, GIF, and WebP signatures determine reaction image response types; unrecognized objects remain downloads with `application/octet-stream` and `nosniff`.
Media is fetched on client request and uses the existing per-object limit and globally bounded LRU cache.
The reaction index is built transactionally during startup, before this instance starts sync or serves requests; plan a maintenance restart for a large event store.
Displaying these images in Axon's reference clients is separate client work.

## Database encoding

Axon's database must use the `UTF8` encoding, and the server refuses to start on any other.
The Docker Compose stack, the Debian and RPM packages, and the Homebrew caveats all create a `UTF8` database.
A plain `createdb` copies the encoding of the cluster, and `initdb` under a `C` or `POSIX` locale gives `SQL_ASCII`, which Axon cannot use.
Check with `psql -d axon -c 'SHOW server_encoding'`.

To move an existing database, stop `axon-server`, copy the data into a new `UTF8` database, and swap it in under the old name, running each command as a PostgreSQL superuser:

```sh
createdb -E UTF8 -T template0 --locale=C -O axon axon_utf8
bash -o pipefail -c 'pg_dump --encoding=UTF8 axon | psql -q -v ON_ERROR_STOP=1 -d axon_utf8' &&
  psql -c 'ALTER DATABASE axon RENAME TO axon_old; ALTER DATABASE axon_utf8 RENAME TO axon'
```

Start the server, and once it works, `dropdb axon_old`.
The rename runs only if the copy succeeded.
`--encoding=UTF8` makes PostgreSQL check every byte as it dumps; a dump in the old encoding would load bytes that are not UTF-8 into the new database unchecked.
If the copy reports an invalid byte sequence, drop `axon_utf8` and open an issue, since Axon itself only writes UTF-8.
The pipe writes no dump file, which would hold your decrypted message history.
The `C` locale accepts `UTF8` on any cluster, and Axon's queries do not depend on the locale.
The copy carries everything inside the database, but not what is set on the database itself: `ALTER DATABASE axon SET` and `ALTER ROLE ... IN DATABASE axon SET` parameters, grants on the database, and its comment.
None of the install methods set these; if you added any by hand, `psql -c '\drds'` and `psql -c '\l+ axon_old'` list them after the swap, to re-apply on `axon`.

## Database deadlines

Every server database connection has PostgreSQL statement and lock deadlines, including connections replaced after a request is canceled.
Ordinary statements default to 10 seconds, lock waits to 3 seconds, and pool acquisition to 5 seconds.
Hot timeline, media, and relation reads use a separate pool with `max_connections` slots.
Status and search indexing each reserve another connection, so a slow status query or bulk maintenance cannot block those reads or live indexing.
Status uses exact event totals maintained by database triggers instead of counting the event table on each request.
If its progress query fails, status still returns build, sync, management, and disk information, with `backfill.progress_available=false`.
Bulk maintenance shares another connection with a 120-second statement deadline; startup migrations and developer database repair use a 600-second statement and lock deadline.
Idle transactions are terminated after 30 seconds so an abandoned transaction cannot hold locks indefinitely.
These are per-statement deadlines, not a deadline for an entire multi-step operation.
A timed-out SQL statement fails and rolls back its writes; a canceled HTTP response does not prove that a write failed to commit.

Upgrades apply schema migrations at startup, before the server accepts requests.
A migration that adds a column or index to the `events` table holds it locked until the migration commits.

The member redaction repair migration builds partial indexes on `room_state` and `events` in one transaction.
Each build scans the full table and blocks writes to that table until the transaction commits.
For large installations, time the upgrade on a disposable copy of comparable size before scheduling downtime.
Check each build against `migration_statement_secs` and allow time for both builds before the server can accept requests.

The inline-media upgrade builds both its pending-row and GIN indexes non-concurrently and seeds historical redaction proofs before accepting traffic.
The historical proof seed and its search-outbox fanout run as one unbatched startup statement under `migration_statement_secs`, just like the index builds.
A timeout rolls back that migration and prevents startup; increase the deadline and restart to retry.
Plan a maintenance window for large event stores; this startup work is separate from the paced inline-media repair afterward.
After startup, the search worker drains the potentially large new outbox backlog in its normal bounded batches.
The thread-summary index (#763) took 96 seconds on a 2.7 GB `events` table, of which the backfill and the index build are separate statements under the 600-second deadline.
On a much larger database, raise `migration_statement_secs` for the upgrade if a statement times out; the failed migration rolls back and runs again at the next start.
A migration that rewrites many rows, as that one does, leaves index-only scans reading the table itself until autovacuum next processes it.
To get the faster plans at once, run `VACUUM (ANALYZE) events;` after the upgrade, or `VACUUM (PARALLEL 0, ANALYZE) events;` in a container whose `/dev/shm` is small (Docker's default is 64 MB).

Configure these values under `[database.timeouts]` in [axon.toml.example](../axon.toml.example), or through overrides such as `AXON_DATABASE__TIMEOUTS__STATEMENT_SECS=20` and `AXON_DATABASE__TIMEOUTS__MAINTENANCE_STATEMENT_SECS=240`.
All deadlines must be between 1 and 86400 seconds; zero is rejected.
The statement deadlines must satisfy `statement_secs <= maintenance_statement_secs <= migration_statement_secs`.
Changes take effect after restarting the server.
On a slow machine, increase the relevant statement deadline while keeping lock and acquisition waits short enough to surface contention promptly.
The database must allow `2 * max_connections + 3` server connections, plus connections from CLI commands and other database users.
Short-lived token/OAuth commands verify one ordinary connection and open other pools only if needed; the server still verifies its entire budget before serving.

Account deletion and room purge commit event deletions in batches of at most 1000 rows, each with atomic search-cleanup obligations.
An interrupted account teardown retains its existing `deleting` breadcrumb for boot reconciliation; purge-on-leave queues a durable event watermark and wakes the supervised cleanup worker immediately, with retries every 30 seconds and after restart, without delaying sync on bulk deletion.
Wakeups schedule a bounded page of pending rooms; a backlog or slow maintenance operation can delay a particular room.
When purge-on-leave is enabled, ingestion skips events from rooms the SDK has marked left or banned, including the departure batch, so late callbacks cannot recreate purged data.
Each cleanup batch that deletes history also resets the history-backfill cursor atomically, allowing deleted history to be fetched again even after a rejoin.
Retries that delete no history preserve the current cursor.
Local leave state and its purge intent commit together, so an enqueue failure cannot leave a successfully saved leave without its cleanup obligation.
A later leave advances a pending watermark; retrying an earlier leave keeps its captured watermark so later rejoin events survive.
Retry pages rotate past persistent failures so the first 100 failing rooms cannot starve all later rooms.
Room cleanup removes only events captured by that watermark and enqueues per-event search removals, preserving later messages and rejoin metadata.
[ADR 0147](adr/0147-cross-signed-bridge-messages.md#durable-replay-protection) records account-scoped replay fingerprints in `megolm_replay` for successful Megolm decryptions, including linked reads.
This applies regardless of bridge selection and the insecure-device setting.
Existing plaintext without authenticated evidence has no retroactive coverage.
The SDK withholds plaintext on conflict or database failure, with a two-second budget per check on the ordinary write pool.
A pending encrypted envelope prevents a different message from reserving its event ID while keys are missing.
History, gap and verification pagers retry the same page on temporary ledger failures.
Startup recovery leaves failed writes and replacement rows eligible for a later boot.
Allow roughly 375 MiB per million distinct bindings including indexes, based on a local PostgreSQL sample.
Replay fingerprints survive room purge because the SDK can retain the corresponding sessions, and account deletion removes them in batches of at most 1000 rows.
Room-summary rebuild remains transactional on the maintenance pool; account/session-wide pending-UTD scans use its longer deadline too.
Sync ingestion writes one event per statement; unread projections operate on one row per room; live search drains use indexed, limited outbox batches with ordinary deadlines.
Search-index seeding and outbox pruning use their own connection and the longer maintenance deadline.
Search-outbox pruning commits batches of at most 1000 rows so interruptions leave a safely retryable prefix.
Stale refresh-token cleanup runs in the background at most once per minute, with one sweep in flight across the server's store handles; cleanup failure does not reject token issuance or rotation.
Refresh tokens beyond the 30-day retention horizon are treated as unknown even if physical cleanup is delayed.
Session settings are initialized after connection, supporting direct PostgreSQL and session-mode poolers without a startup `options` parameter.
Besides the deadlines above, every Axon connection sets `jit = off`.
Axon's queries are short and index-driven, so JIT compilation only adds time: on a store of about 2.6 million events it added about 2.4 seconds to each media request (#1294).
For PgBouncer, retain sqlx’s existing `ignore_startup_parameters = extra_float_digits` setting; ignoring `options` is unnecessary.
Transaction-mode poolers are unsupported: session deadlines and session advisory locks require a stable backend connection, as described in [PgBouncer’s feature matrix](https://www.pgbouncer.org/features.html).
See [ADR 0112](adr/0112-bounded-database-work-and-pool-isolation.md) for the pool topology, transaction audit, and remaining maintenance tradeoffs.
Query and pool timeout failures use existing API error responses and request-error logging; cleanup failures log a redacted diagnostic category and retry on later activity.

## Homeserver load gate

Axon's background requests to a homeserver pass a load gate first ([ADR 0122](adr/0122-homeserver-load-gate.md)): history backfill pages, upstream room probes, key-backup downloads, and the supplementary state long-poll that carries image packs, guest access, and server ACL.
Each homeserver origin has one gate, shared by every account on the server.
It admits two background requests at once to start, grows to four after fast successes, and halves on a timeout, 5xx, 429 or transport error.
A timed-out request keeps its slot for 15 minutes, because the homeserver may still be working on it.
At a limit of zero a circuit breaker stops all background requests, then sends one probe after a cooldown of 1 to 30 minutes, once no held slots remain.
Requests a user is waiting on, such as sends, joins, recovery and manual re-decryption, never wait on the gate.
When one of them times out or fails with a 5xx, 429 or transport error, it halves the limit too, but never below one, so a struggling homeserver slows background work before it slows users.
An upload's timeout is the exception: it doesn't count, because it depends on the file's size and the server's own uplink.
`GET /v1/status` lists each gate under `homeservers`: its limit, active and held slots, waiting requests, and breaker state.
The gate's state is in memory and starts fresh on restart.
Its constants are not configurable.

## Holes in synced history

Sliding sync delivers at most `sync.timeline_limit` (default 20) new events per room in each response.
When more than that reach a room between two responses, the homeserver sends only the newest ones and marks the room `limited`.
Axon records every such hole and fetches the missing events from `/messages` ([ADR 0140](adr/0140-fill-limited-sync-gaps.md)).
A busy room while sync is slow, a restart after an outage, or a bulk import can each leave one.

- The live ingestion handler writes one `room_timeline_gaps` row per hole, from the SDK's room-update broadcast, logged at `INFO` as "limited sync left a hole in the room's history".
  The row commits before the response's events are stored and before the SDK saves its sync position, so a restart cannot skip it.
  An insert the database refuses is retried for up to 30 seconds while sync waits on it, then from memory with the same room, token and batch; until it commits, a restart loses that hole, which is logged at `ERROR`.
  A room's first response is also `limited`, but nothing was stored before it, so that row is dropped unpaged (a `DEBUG` line): history before a room's first window is backfill's job.
- The backfill task pages each row backward, ahead of ordinary backfill pages and through the same load gate, disk guard and throttle.
  Each page is bounded by the room's marker, the live-stream `prev_batch` of an earlier response, which Synapse compares with the order in which it received events.
  So the walk also finds a federated event that arrived in the hole but was sent long before, which room history lists below events already stored.
  The hole closes when Synapse has nothing left above the marker, and logs at `INFO` with its `pages_fetched` and `events_recovered`.
  Without a marker it closes on the first page that holds an event Axon stored before the hole was detected, and can miss such late events.
  That is so for a room's first hole after the upgrade if no ordinary update came before it, after a rejoin, after the homeserver rejects a token, after two failures in a row that end in a timeout (a `WARN` line), and on a homeserver other than Synapse.
  A row that recovered nothing logs "limited sync had nothing missing" instead: a room coming back into the sliding-sync window can be reported `limited` with no hole.
  Failures back off and park as backfill rooms do (ADR 0121); a rejected token restarts the row from the room's live end.
  A page with an event the store could not write keeps its token and backs off the same way, for gap rows and ordinary backfill alike, so the event is fetched again rather than skipped.
  So does a gap row whose page lookup or update the store failed.
  The one exception is an event whose own values the database rejects (SQLSTATE class 22, 23 or 54), such as JSON with a `\u0000` escape that Postgres `jsonb` refuses.
  It would fail on every attempt, so it is logged at `ERROR` ("the store rejects this event's values; skipping it") and skipped, and cannot hold a room's cursor for good.
  Any other error, including one that would refuse every write (a broken connection setup, a schema mismatch), holds the page, so it can't skip events wholesale.
- When live sync cannot write a delivered event, Axon journals its event ID and room in the account's local SDK store before the SDK advances the sync position.
  The gap worker transfers these repairs to Postgres when writes are available, including after a restart.
  If a previous repair is still waiting in the local store, a later response with its own write failures holds its checkpoint while promotion retries with backoff.
  The account stops receiving room updates until the checkpoint can advance.
  Live write repairs page from the room's live end and close when all their failed events are stored.
  After 100 pages, a repair saves its cursor and waits at least one minute before continuing into older history.
  If it exhausts available history with events still missing, it parks with `failure=missing_live_events` and retries from the live end.
- The task runs even when `sync.backfill_enabled = false`; it skips ordinary backfill and still fills these holes.
  `sync.backfill_target_depth` does not apply to them.
- Markers are kept in `room_sync_markers`, saved every ten seconds, and only while every hole seen so far has its row.
  A crash can lose the newest ones, which only makes the next walk re-read more.
  A room's marker goes when the account leaves the room.
- If the broadcast lags, the watcher cannot tell which lost responses were limited, so it probes every joined room that stored events during the lag, back to its marker if it has one (a `WARN` line with the boundary and the number of rooms).
- `GET /v1/status` reports `history_gaps`: `open` rows, of which `parked` and `awaiting_batch` (waiting for the limited batch to be stored), and `events_recovered` since the server started.
- Rows go with their account, and with their room when purge-on-leave removes it.

`sync.timeline_limit` must be at least 1; startup rejects 0.

Holes that existed before this release have no rows, so a one-time verification pass finds them (ADR 0140 decision 4):

- After the upgrade, the migration queues one `room_history_verify` row for every room with stored events, and the pass starts on its own.
  It logs "verifying the stored history of joined rooms" at `INFO` when it starts and "every joined room's stored history has been verified" when it finishes.
- The backfill task walks each joined room from its live end, most recently active room first, and stores every page; events already stored are no-ops.
  It alternates one verification page with one ordinary backfill page, and takes every page while ordinary backfill has none.
  A room with an open gap row waits for it, since that row is filling the same newest history.
- A walk closes on the page that holds the room's lowest-`id` event, the first one Axon stored.
  If the homeserver no longer serves that event (it purged the room), the walk closes after 500 events in a row that were neither stored nor newer than the room's first stored events ("passed below the room's stored history", `INFO`).
  Otherwise it ends at the room's start, logged at `WARN`.
  A walk whose pages time out three times in all is closed as `timed_out`, also at `WARN`.
  The homeserver is then most likely fetching the room's history over federation for every page (a room it purged, or one under a retention policy).
  What the walk recovered is kept, and the management action can queue it again.
- A walk that stored missing events logs "stored history that was missing from the room" at `WARN`, once per room, with `events_recovered`.
  Each page logs at `DEBUG` with `inserted` and `already_stored`.
- Rooms the account is not in wait, and are walked if it rejoins them before purge-on-leave removes them.
  Failures back off and park as backfill rooms do (ADR 0121).
  Ten empty pages in a row count as a failure, so a homeserver that keeps answering with empty pages parks the room.
  A walk restarted while it was in flight (by the management action, an expired gap row, or a purge) stops and is read again: every write names the walk's generation.
- `GET /v1/status` reports `history_verify`: `rooms_pending` (joined rooms not yet verified), of which `rooms_held` (waiting on a gap row) and `rooms_parked` (failing, retried about once a day), then `rooms_not_joined`, `rooms_complete` (of which `rooms_timed_out`), and `events_recovered`.
  Rooms the account left are recorded as `rooms_not_joined` only from five minutes after startup, once the room list has loaded.
- `POST /v1/management/accounts/{account_id}/history-verify` queues the pass again, for one room (`{"room_id": "…"}`) or every room of the account (`{}`).
- A limited row dropped unpaged because none of its batch was stored within 10 minutes queues its room's walk again, which finds the hole from the live end.
- `sync.history_verify_enabled = false` turns the pass off, for an operator who must avoid its one-off load on the homeserver.
  It runs whatever `sync.backfill_enabled` says, and `sync.backfill_target_depth` does not apply to it.
- Rows go with their account, and with their room when purge-on-leave removes it.
  A rejoined room the purge keeps restarts an unfinished walk.

`scripts/gap-fill-test.sh` exercises the whole path against a local Synapse ([integration testing](integration-testing.md#gap-fill-adr-0140)).

## Room bridge selection

The [bridge selection API](server-admin.md#selecting-a-bridge-for-an-encrypted-room) stores at most one bot ID per `(account_id, room_id)` in PostgreSQL's `room_bridges` table.
The value belongs to the account and survives room summary rebuilds and sign-in with a new device on that account.
The separate **Exclude insecure devices** setting resets to off on a fresh device.
Deleting the account removes its selections.
A room purge removes its selection with the other room metadata unless a rejoin or newer events preserve the room.
These local reads and writes make no homeserver calls and have no effect on message acceptance.

## Upload limit

A client can upload a file only if Axon's `media.max_upload_bytes` (default 100 MiB) and the homeserver's `m.upload.size` both allow it ([ADR 0143](adr/0143-stream-staged-media-uploads.md) section 6).
Axon reads each account's `m.upload.size` from `GET /_matrix/client/v1/media/config`, or the legacy `/_matrix/media/v3/config` on a homeserver older than Matrix 1.11.
It advertises the lower of the two as `media_upload_limit` on `GET /v1/accounts` and `GET /v1/accounts/{account_id}`:

```json
"media_upload_limit": { "max_bytes": 52428800, "homeserver_max_bytes": 52428800 }
```

- `max_bytes` is the largest body `POST /v1/accounts/{account_id}/media/uploads` accepts.
  A larger one is a `413`, refused before staging when its `Content-Length` already says so, and otherwise as soon as the streamed body passes the limit.
  A missing or inactive account is still a `404` or `403` first.
  A send rechecks the limit when it claims the staged file, in case the limit dropped after staging.
- `homeserver_max_bytes` is `null` when the homeserver's limit is unknown, and `max_bytes` is then `media.max_upload_bytes`.
  It's unknown when no answer has arrived yet, when the lookup failed, when the homeserver sent no `m.upload.size`, or when the account has no connected client.
  It can also be lower than the homeserver now allows: see the SDK's limit below.
- A server older than this field omits `media_upload_limit`, and clients keep their own fallback limit.

Account reads never wait for the homeserver.
A missing or hour-old answer starts one lookup for that account, under the homeserver's load gate, with a 10 s request timeout.
A failed lookup is retried after a minute, and one the load gate turns away after 5 s.
Every media upload reports a refusal as too large: an attachment, its thumbnail, a link-preview image on a send or an edit, and a room or profile avatar.

- A homeserver or proxy `413` asks for a fresh lookup, even while the answer is fresh, and keeps asking after a failed one until a lookup succeeds.
- The Matrix SDK caches `m.upload.size` on the client's first upload and refuses anything above it until the client is rebuilt, so a limit the homeserver raised later is not usable yet.
  The SDK's refusal carries that cached size, and Axon caps `homeserver_max_bytes` at it until the client is rebuilt (a reconnect after a failed sync, a re-login, or a restart).

Lookups log under `upload limit:`, at `INFO` when the homeserver's limit changes and at `WARN` when a lookup fails.
Refusals log `error_kind="upload_too_large"` at `WARN`.

Raising the limit takes more than `media.max_upload_bytes`: the homeserver's own limit and any reverse proxy in front of either server must allow the size too.

## Staging uploads

`POST /v1/accounts/{account_id}/media/uploads` streams the body to a file under `media.uploads_dir`, and a later send claims it ([ADR 0143](adr/0143-stream-staged-media-uploads.md) sections 5 and 6).
The body has no total deadline: a large file over a slow link is staged as long as it keeps arriving.

| Setting (`[media]`)           | Default                                       | Meaning                                                                                                       |
| ----------------------------- | --------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `max_concurrent_uploads`      | 4                                             | Uploads written at once. Another waits for a writer.                                                          |
| `upload_request_timeout_secs` | 60                                            | The longest wait for a writer, and, separately, for finalising an upload (flushing it to disk, recording it). |
| `upload_stall_timeout_secs`   | 60                                            | Cancels an upload when none of its body reaches the file for this long.                                       |
| `max_staged_upload_bytes`     | `max_concurrent_uploads` × `max_upload_bytes` | Most bytes staging holds on disk at once, across accounts. Must not be less than `max_upload_bytes`.          |

No writer in time, a stalled body, a slow finalisation and a full budget (below) are each a `503 service_unavailable` with its own message, and the client can retry.
The upload's file is removed, and its writer and bytes freed, only once any write still running has stopped.

The staging budget counts uploads being written, staged files that have not been sent, and files a send has claimed, until each file is deleted.
A body with a `Content-Length` reserves that length before it waits for a writer; one without reserves as it arrives, and is refused up front if the budget has no byte left.
An upload that would pass the budget gets `503` with the message `staged upload budget is full`, which is distinct from the generated-thumbnail quota's `generated thumbnail staging quota reached`.
Space comes back when a send completes, when the client deletes the upload, when the expiry sweep removes an upload unsent after `staged_upload_ttl_secs`, and, at the sweep's next pass, when the account is deleted.

The default budget is sized for concurrency: room for `max_concurrent_uploads` uploads of `max_upload_bytes` each, in flight at once.
It is not sized for a backlog. An upload that is never sent keeps its bytes until the expiry sweep removes it, 24 hours later at the default TTL.
At the defaults, four abandoned 100 MiB uploads fill the budget, and every upload is refused until they expire or are deleted.
Raise `max_staged_upload_bytes` if clients stage large files well ahead of sending them, or if the server logs `stage_upload refused: staged upload budget is full`.
Shortening `staged_upload_ttl_secs` also frees abandoned uploads sooner, but it also limits how long a client may wait between staging and sending.
At startup the server counts the staged files from the database, after removing temporary and row-less files, before accepting uploads.
Files are flushed to disk, with their directory entry where the platform supports it, before the database records them.

The budget and the media cache (`media.max_bytes`) are separate.
When `uploads_dir` and the cache directory share a volume, it needs room for both, plus the server's other data.
At the defaults that is 400 MiB of staging beside a 5 GiB cache.

## Image sends

For staged sends, `media.send_thumbnails` defaults to `true`.
Axon reads image dimensions from supported headers and generates thumbnails for eligible PNG, JPEG, WebP, and GIF images without a client-supplied thumbnail.
Set `media.send_thumbnails = false` to skip generation while keeping the dimension probe.
Inspection has five seconds to finish, including the decoder permit wait.
An image still sends if the thumbnail cannot be generated in time.

## Room and member avatar downloads

The media proxy accepts an avatar referenced by current, unredacted room or member state when the requesting account is active and its own join event is unredacted.
`GET /v1/accounts/{account_id}/rooms/{room_id}/members` can also include an avatar from the SDK's cached member profile.
Axon records the fallback before returning it.
Authorization lasts while the same member and join events remain current, until a later successful profile read replaces or clears the URL.
Avatar references serve raster images and carry no stream ticket authority.
Full images and thumbnails share this check and use the existing bounded on-disk media cache.
The proxy checks authorization before serving cached bytes or returning a conditional `304`.

## Media streaming

Video and audio (`video/*` and `audio/*` by the event's `info.mimetype`) stream from the homeserver as they arrive ([ADR 0139](adr/0139-stream-large-video-and-audio.md)).
The first bytes leave Axon as soon as the first chunk arrives, encrypted attachments are decrypted chunk by chunk, and the object is cached once it has been verified.
Images, files and thumbnails keep the buffered path, which checks an encrypted attachment's hash before serving any byte.

A streamed object's SHA-256 can only be checked after its last byte, so a response withholds the object's last 64 KiB until then and is aborted, not finished, if the check fails.
A failed check is remembered for 10 minutes, so a retry gets `422 media_undecryptable` at once.

| Setting (`[media]`)      | Default | Meaning                                                                                                                          |
| ------------------------ | ------- | -------------------------------------------------------------------------------------------------------------------------------- |
| `fetch_timeout_secs`     | 60      | Deadline for a stream slot plus the homeserver's response headers; past it, a retryable `503`. Bounds a whole buffered download. |
| `stall_timeout_secs`     | 30      | Cancels a streamed download that delivers no bytes for this long. A stream has no total-duration limit.                          |
| `max_concurrent_streams` | 4       | Streamed downloads open to the homeserver at once, separate from `max_concurrent_downloads` for buffered media.                  |
| `max_stream_bytes`       | 2 GiB   | Largest streamed object (`413` above it). Must not exceed `max_bytes - max_object_bytes`; unset, it is lowered to that bound.    |

A streamed download reserves its declared length in the cache before reading its body, and runs to completion even if the viewer goes away.
When the other streams' reservations leave no room, the request gets a retryable `503` rather than waiting.
A `503` for a stream that could not start, for want of a slot, an upstream answer or room, carries `Retry-After: 5`.

Two configurations change this:

- **A small cache.** With `max_stream_bytes` unset and a cache smaller than about twice `max_object_bytes`, the stream limit would fall below `max_object_bytes`. Streaming would then refuse objects the buffered path serves, so video and audio stay on the buffered path and startup logs a warning. An explicit `max_stream_bytes` always streams.
- **A disabled cache** (`enabled = false`). Video and audio still stream, and requests made while a download runs share it, but nothing is kept afterwards. Each later request downloads the object again, as a buffered object does with the cache disabled.
  `max_bytes` still bounds the staging files that streams in flight hold, so the `max_stream_bytes` check and the small-cache fallback above apply as they do with the cache on.

Clients keep their own limits.
The web client plays video and audio from a stream ticket (below), so playback starts before the download finishes and the client sets no size limit of its own.
In the macOS, Windows, iOS and Android shells the media element loads the ticket through the shell's `axon-media` scheme, which forwards it to the ticket route ([ADR 0139](adr/0139-stream-large-video-and-audio.md) section 7).
The Linux shell's player cannot load a custom scheme, so there it loads the ticket from a loopback HTTP server in the shell (`127.0.0.1`, a per-launch port and token), which forwards it the same way and streams the response through unbounded.
The scheme returns at most 4 MiB per response, and reads the object in 4-MiB-aligned blocks of up to 4 MiB, held in memory only (at most 32 MiB), so a player that reads one sample at a time costs the server one request per block rather than per sample.
Once a read is served from a complete block, the next block is fetched ahead of the player.
The TUI still refuses media over 20 MiB.
A video or audio event whose `info.mimetype` is missing, generic (`application/octet-stream`), has parameters or does not start with a lowercase `audio/` or `video/` is served as `application/octet-stream`, which no ticket covers, so every client buffers it as before ([issue 1182](https://github.com/matrix-axon/matrix-axon/issues/1182)).

### Stream tickets

A `<video>` or `<audio>` element cannot send a bearer token, so a client asks for a stream ticket (`POST /v1/media/{account_id}/{server_name}/{media_id}/stream-ticket`) and loads the path it returns, `/v1/media-stream/<ticket>`, without one ([ADR 0139](adr/0139-stream-large-video-and-audio.md) section 5).
The ticket is a credential for that one object.
It stops working 30 minutes after its last use, 12 hours after it was issued, when the token that minted it is revoked or expires, when the owning event is redacted, or when the server restarts.
A use is a request served without error; a request that fails does not keep the ticket alive.
These checks run when each request starts, so a response already streaming when the token is revoked runs to its end, as a bearer-authenticated media response does.
Each credential session holds at most 32 tickets.
Issuing a ticket logs at `INFO` with the account, MXC URI, token id and session id, and a refused ticket logs at `DEBUG`; neither records the ticket.

Axon's own request log records `/v1/media-stream/{ticket}` in place of the ticket.
**A reverse proxy in front of Axon must do the same in its access log**, or every media range request writes a usable ticket to disk:

- The packaged nginx and Apache sites (`packaging/proxy/`) already do. An nginx or Apache site written before this release, or any other proxy configuration, needs the same `log_format` or `LogFormat` change; copy it from those files.
- Caddy keeps no access log unless the site has a `log` block. The packaged Caddy site shows a `log` block that filters the ticket out of `request>uri`; use the same filter in any site that logs.
- Any other proxy: rewrite or drop the request path for `/v1/media-stream/` in its access log.
- Under a [base path](#base-path), the browser requests `/axon/v1/media-stream/<ticket>`, and a pattern anchored at `/v1/` misses it. The packaged files' patterns are not anchored; their prefixed variants show how to keep the prefix in the logged line.

A proxy's error log can still contain a ticket, in the request line of a proxied request that failed. Keep error logs private.

## Streamed media sends

`send-media` streams the original from its staging file to the homeserver's `POST /_matrix/media/v3/upload` instead of reading it into memory ([ADR 0143](adr/0143-stream-staged-media-uploads.md) section 4).
In an encrypted room each 64 KiB chunk is encrypted as it is read (AES-256-CTR, with SHA-256 over the ciphertext), so a send holds a few chunks of the original in memory whatever its size.
The request carries the staged length as `Content-Length`, follows no redirect and is never retried, apart from one resend after the SDK refreshes an expired access token.
Thumbnails and bundled preview images are small and still go through the SDK's buffered upload.

| Setting (`[media]`)                     | Default | Meaning                                                                                                    |
| --------------------------------------- | ------- | ---------------------------------------------------------------------------------------------------------- |
| `upstream_upload_stall_timeout_secs`    | 60      | Cancels an original's upload when the homeserver takes none of it for this long.                           |
| `upstream_upload_response_timeout_secs` | 60      | How long the homeserver has to answer once the last byte is sent; raise it for slow media finalisation.    |
| `max_concurrent_upstream_uploads`       | 4       | Originals uploading at once. A send waits for a slot within its deadline, separate from staging's writers. |

`send-media` still answers synchronously, so `upstream_upload_timeout_secs` still bounds the room lookup and the original's upload as a whole, and the 100 MiB upload limit is unchanged.

### Delivery confirmation for text, stickers, and synchronous media

The `message_send_receipts` capability advertises `POST …/send-status/{txn_id}` for a text or sticker and `GET …/send-status/{txn_id}` for its outcome.
Polls, votes and poll ends take their `txn_id` in their own routes, and `GET …/send-status/{txn_id}` reports them too.
Axon reserves the client transaction in `message_send_receipts` before dispatch and sends the event with Matrix transaction `axon-message-{receipt_id}`.
Axon releases the reservation after a definite refusal, including a timeout during room lookup or event preparation.
The same client transaction can retry after a refusal.
When Matrix explicitly rate limits the event, Axon returns `429` and forwards the homeserver's wait in `Retry-After` if supplied.
After an ambiguous failure, the reservation stays in place and a replay cannot dispatch again.
The send result or a later own event from sync confirms the receipt and supplies its event ID.
Confirmed receipts remain for the account's lifetime so replay stays safe across a server restart or a Matrix device change.

`GET …/send-media/status/{txn_id}` checks for a synced media event under the account, room, sender, and synchronous media transaction.
A response without confirmation gives the client no authority to send the file again.

### Asynchronous media sends

`POST /v1/accounts/{account_id}/rooms/{room_id}/send-media/async` takes the `send-media` body with a required `txn_id` ([ADR 0143](adr/0143-stream-staged-media-uploads.md) sections 1, 2 and 5).
`GET /v1/capabilities` advertises it as `send_media_async`.
It runs `send-media`'s checks, answers `202` with the send's status and a `Location`, and a worker uploads the media and sends the event afterwards.
The client reads the status from `GET …/send-media/async/{send_id}` or receives it as `media_send.updated` on `/v1/ws`.
The original's upload has no wall-clock bound, only the stall and response bounds above, so this route is what a client uses for a file that takes longer than `send-media`'s deadline.
The upload limit is still 100 MiB by default; raising it is [issue 1211](https://github.com/matrix-axon/matrix-axon/issues/1211).

Each send is a row in `media_sends`, keyed by account, room and `txn_id`, and its staged uploads belong to it until it ends.
A repeat of an accepted request returns the send's status and sends nothing.
A failed send that allows a retry can be admitted again with `retry_of`; its uploads stay staged for at most 15 minutes after the failure.
The event request goes out only after a dispatch marker is committed, and an attempt that may have reached the homeserver without an answer ends `outcome_unknown` and is never sent again.

An `outcome_unknown` send becomes `sent` when sync brings back an event from the account's own user in that room whose `unsigned.transaction_id` is the attempt's Matrix transaction ID, `axon-media-async-<send_id>-<attempt>` ([issue 1464](https://github.com/matrix-axon/matrix-axon/issues/1464)).
So does a send whose event request the homeserver rejected after it went out, because the event is in the room after all.
If sync sees that event before a retry of the send is accepted, the send can no longer be retried into a second one ([issue 1539](https://github.com/matrix-axon/matrix-axon/issues/1539) covers a retry accepted first).
The homeserver includes that field only for the device that sent the event, and it survives decryption, so encrypted rooms reconcile the same way.
Sync records it whether the event arrives live or in a page of history, and even if the event itself could not be stored or belongs to a room purged after leaving (`sync.purge_on_leave`).
An attempt whose event sync has seen settles `sent` when its own answer arrives, even if that answer was lost or reported a rejection.
A retry of a rejected attempt whose event is stored is answered with the `sent` status and sends nothing.
Every 15 seconds the worker's maintenance pass also settles any such send whose event is stored, in case sync could not record it.
Each such change increases the status `revision` and goes out as `media_send.updated`.
Without such an event the outcome stays as it was, and an `outcome_unknown` send is never dispatched again.

Logging an account out ends that evidence, so logout settles its sends first.
From the moment logout begins, no send is accepted and no event request goes out for the account, and a login that follows cannot revive an admission or attempt of the old session.
Queued sends, and running ones that had not sent their event request, fail with the retryable code `account_unavailable`, so a retry after the next login sends them under the new session.
A running send whose event request was already out ends `outcome_unknown`.
While its sync is still running, logout then waits up to 5 seconds for the events of `outcome_unknown` sends to come back, and stops waiting as soon as none is left.
Once sync stops, any send whose event is stored settles `sent`, and every other `outcome_unknown` send, and every send rejected after its event request went out, has `reconciliation_open` set to `false` for good, even if a new device later sees the event.
Each change goes out as `media_send.updated`, and the status remains readable after logout.

These limits are fixed:

- At most 16 sends are admitted, queued or running at once, across all accounts.
  Beyond that a new send gets `503` with `Retry-After` before any upload is claimed.
- Queued sends run in turn across accounts, `media.max_concurrent_upstream_uploads` at once, and only once the account's sync is `ready`.
- A send that waits 15 minutes for a worker fails with the retryable code `queue_timeout`.

At startup, before any upload is touched, Axon releases admissions a restart interrupted, queues again any attempt that had not reached its dispatch marker, and settles any that had as `sent` if its event is stored and `outcome_unknown` otherwise.
For an account that is logged out, it then finishes the logout's settlement: those attempts fail as `account_unavailable`, and reconciliation closes.
Logs at `INFO` record each send's acceptance, start and settlement with its account, room, send id, attempt, state, event id or error code, and timing, and each reconciliation with the event that proved it.

## Base path

`[server] base_path` (`AXON_SERVER__BASE_PATH`) is the path at which clients reach the server, API included ([ADR 0144](adr/0144-serve-the-web-client-under-a-path.md)).
It defaults to `/`, which changes nothing.
With `base_path = "/axon"`, the API is at `/axon/v1/` and the probe at `/axon/healthz`.

- The value must begin with `/`; a trailing slash is removed, and segments may hold only letters, digits and `-` `.` `_` `~`, with no empty, `.` or `..` segment.
  `/axon`, `/axon/` and `/apps/axon` are valid.
- Its first segment must not be one the server answers at the root: `v1`, `healthz`, `bootstrap`, or, when the binary carries the web client, one of the bundle's top-level names (`assets`, `index.html`, `version.json`, ...).
  The server refuses to start otherwise.
- Requests are accepted with and without the prefix, so the server works behind a proxy that strips the prefix and one that passes it through, and scripts that call `/healthz` keep working.
  The prefix is matched by whole segments: under `/axon`, `/axonx/` is not stripped.
  The server never redirects between the two forms.
- The request log records the path after the prefix is removed, so stream tickets are redacted as at the root.
- The bootstrap URL printed at startup, the bootstrap page's form and sign-in links, and the "no web interface" page all include the base.
  When the server serves the web client and `server.web_client_url` is unset, the bootstrap handoff goes to the base (`/axon/`) instead of `/`, and writes the token under the key the web client at that base reads (`axon.token@/axon`).
- `oauth.external_base_url` is not derived from the base path, because it also names the public scheme and host.
  The server warns at startup when its path does not end with the base path.

- The embedded web client is served under the base too.
  At startup the server rewrites the bundle's one `<base href="/">` to the base (`<base href="/axon/">`) and recomputes that file's ETag; nothing else in the bundle changes.
  A bundle without the marker, such as an `AXON_WEB_DIST` built before ADR 0144, stops startup under a base path; set `server.web_client = false` to serve the API alone.
- The web client keeps its browser storage per base (`axon.token@/axon`, the `axon-cache@/axon` database), so two instances on one hostname do not share a sign-in, and changing the base signs the browser out.
- A web client served by something else is relocated with `clients/web/scripts/relocate-web.sh <dist> <base>`; the Docker stack's `web` container does it at start from `AXON_BASE_PATH`.

[Serving Axon under a path](server-admin.md#serving-axon-under-a-path) is the operator's guide: proxies, OAuth and what two instances on one hostname share.

## Environment variables

Two kinds of `AXON_`-prefixed environment variables exist:

**Standalone vars** — not tied to any config field, used by the CLI directly:

| Variable        | Used by                                    | Meaning                                                                                                                                                                                     |
| --------------- | ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AXON_CONFIG`   | server, all CLI subcommands                | Path to the server config, when not passed via `--config`. Falls back to `./axon.toml`, then `~/.config/axon-server/config.toml` (with a read-only fallback to `~/.config/axon/axon.toml`). |
| `DATABASE_URL`  | server, all CLI subcommands                | Postgres connection string. Also settable as `AXON_DATABASE__URL` or `[database].url`.                                                                                                      |
| `AXON_BASE_URL` | `axon utd redecrypt` (HTTP CLI calls), TUI | Base URL of the running axon-server to call. **Defaults to `http://127.0.0.1:8080` — set explicitly for any non-local server.**                                                             |
| `AXON_TOKEN`    | `axon utd redecrypt`, TUI                  | Bearer token sent with the request, in place of `--token` (web does not consume token from env)                                                                                             |
| `RUST_LOG`      | server                                     | Overrides `log.level` / `AXON_LOG__LEVEL` with a raw `tracing` filter directive.                                                                                                            |

On Unix, config discovery ends with `/etc/axon-server/config.toml`, where the `.deb` and `.rpm` put the service's config, so `sudo -u axon axon-server token issue --label laptop` on a packaged install needs no `--config`.
A user's own file still wins over it.
When that file exists and the invoking user cannot read it, a command with no other configuration (no file, no `--config`, no `DATABASE_URL` or `AXON_*` variables) fails and says to run as the service's user; environment-only configuration and `axon-server init` are unaffected.

TUI-specific display vars (`AXON_FONT_SIZE`, `AXON_IMAGE_PROTOCOL`, `AXON_NO_IMAGE_QUERY`) are documented in [`clients/tui/README.md`](../clients/tui/README.md).

**Structured config overrides** — every field in `axon.toml` can also be set via `AXON_<SECTION>__<FIELD>` (double underscore between nesting levels), e.g. `AXON_SERVER__PORT=9090` or `AXON_MEDIA__MAX_BYTES=1048576`.
Precedence (lowest to highest): built-in defaults < `axon.toml` < bare `DATABASE_URL` < `AXON_`-prefixed vars.

[`axon.toml.example`](../axon.toml.example) is the full reference for every section and field, with the corresponding env var noted alongside each one.
[`.env.example`](https://github.com/matrix-axon/matrix-axon/blob/main/.env.example) mirrors the same fields in env-var form for anyone who prefers configuring entirely through the environment.
