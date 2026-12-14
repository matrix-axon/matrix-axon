# ADR 0135 — TUI room details and discovery

**Status:** Accepted; implemented in three PRs for [issue 624](https://github.com/matrix-axon/matrix-axon/issues/624): joined-room details, sidebar hierarchy pagination, and discovery browsing.

## Context

[ADR 0114](0114-tui-room-information-from-cached-metadata.md) introduced typed cached metadata in `/whereami`, with polling until server notifications existed.
[ADR 0126](0126-room-detail-acquisition-and-coverage.md) now supplies known-absence confirmations, homeserver details, and `room_details.changed`.
[ADR 0128](0128-paged-space-hierarchy-and-unjoined-room-discovery.md) supplies bounded hierarchy discovery and selected unjoined-room summaries.
The TUI can consume these independently of the web implementation in ADR 0133.

## Decision

### Independent joined-room reads

The popup opens immediately from its selected room summary.
Five independent tasks read `/metadata`, `/info`, `/homeserver_details`, `/upgrade`, and the bounded `/members` projection through Axon.
Each uses the existing 30-second HTTP timeout; metadata and members retain their 2 MiB body limits, homeserver details use 128 KiB, and info and upgrade retain 64 KiB.
No network work runs in input or drawing code.

The one-room cache carries its account and room key.
Each source has its own request generation, abort handle, invalidation flag, and retry schedule.
A running source retains one pending invalidation and starts at most one follow-up when it settles.
A key change or popup close cancels all reads and retries; unmatched or canceled outcomes cannot apply.
A response for the cached room still settles if selection temporarily moves away before the tick replaces that cache; it can launch follow-up reads only when that room is selected again.
Last values and errors stay visible until that source answers again.
A same-room refresh preserves the local member filter and scroll position.

### Freshness comes from persisted-state notifications

| Signal                                                              | Read                                                                         |
| ------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| `room_details.changed` for this account and room, naming `metadata` | `/metadata`                                                                  |
| The frame names `member_counts`                                     | `/info`                                                                      |
| The frame names `homeserver_details`                                | `/homeserver_details`                                                        |
| Reopen, reconnect, or explicit refresh                              | All five sources                                                             |
| `m.room.member` for the room                                        | `/members`, after a two-second pause, no later than ten seconds into a burst |
| `m.room.tombstone` or `m.room.create`                               | `/upgrade`                                                                   |
| `m.room.redaction`                                                  | `/upgrade` immediately and `/members` through the same debounce              |

Ignore unknown source names.
Metadata timeline events do not duplicate the metadata notification.
Successful sources do not poll.
An HTTP transport, timeout, size, status other than 404, or decoding failure retries only that source after 30 seconds, doubling to four minutes.
A notification cannot bypass failure backoff.
Each source permits one early reconnect retry until its scheduled retry runs; reopening or explicit refresh retries immediately.
Closing disables pending retry work while retaining the failure count and deadline; reopening bypasses the deadline without forgetting the failure count.
A different cached room starts with a fresh failure history.
An endpoint 404 is displayed as unavailable from this Axon server and does not schedule automatic retries.
On servers without notifications, snapshots still refresh on reopen, reconnect, and explicit refresh; the TUI does not infer notification support from a quiet socket.

### State labels preserve uncertainty and scope

`absence_confirmed_at` distinguishes unknown cached state from a homeserver-confirmed absence.
A confirmed absence overrides a canonical alias from an older room summary.
Only confirmed absence of encryption permits the label "not encrypted"; redacted or malformed state never does.
Other absent state is labeled as confirmed absent without manufacturing configured values or permissions.
Restricted join-rule membership conditions use the same account's known canonical aliases, including rooms hidden by sidebar filters, and retain room IDs when no nonblank alias is known.
The formatter reads current room summaries so alias changes and removals apply without another metadata read; it performs no extra discovery requests.
`absence_check` reports refresh progress or failure independently of the previous confirmation.
An otherwise unknown server ACL does not add a row for an empty idle check; a confirmation, active check, or failure makes the row useful.

"Advertised aliases" remains the alternative aliases from room state beside the canonical alias.
"Aliases on your homeserver" and "Directory publication on your homeserver" are separate cached homeserver answers, never a federation-wide alias list.
Show each answer's last-answer time, expiration, refresh activity, failure, and future retry deadline when available.
Freshness and retry-deadline notes compare the server/database's Unix-millisecond timestamps with the TUI host's wall clock.
They assume synchronized clocks; a client clock ahead of or behind the server can show or hide these advisory notes incorrectly.
Server acquisition still enforces its own backoff, and the TUI's HTTP retry schedule uses monotonic `Instant` deadlines, so this limitation affects presentation rather than request scheduling.
[Issue 1049](https://github.com/matrix-axon/matrix-axon/issues/1049) tracks a server-relative time basis for the web and TUI labels.
An HTTP failure retains the old value with a stale-data notice; a conclusive denial or a newer answer with a field removed replaces it.
Malformed, oversized, forbidden, missing, unsupported, and future statuses remain explicit.
If either homeserver component is omitted, the other still renders and the missing component reads as unknown.
All server-supplied text uses the existing terminal sanitization and wrapping.
Visible source errors and server acquisition diagnostics remain the debugging surfaces; no private metadata bodies or credentials are logged.

### Sidebar hierarchy pagination (PR 2)

The sidebar replaces its capped `space/children` read with bounded `space/hierarchy` pagination using `enrich=false`.
`app/spaces.rs` remains the membership and freshness owner, with four workers acquired before spawning and held for the whole walk.
This bounds concurrent walks but has a known latency cost: four slow walks can occupy every worker for up to 60 seconds, delaying other visible roots and pending navigation.
The startup selection deadline remains 30 seconds and can fall back to an available room while those walks continue.
The shallow joined-room projection, account filtering, root ordering, collapse state, and navigation are preserved.
Discovered summaries and the hierarchy's `joined` flag do not create navigation targets; the same account's room list remains authoritative.

Each walk requests 100 children per page and allows at most 200 pages, 2 MiB per response, 16 MiB in total, and 60 seconds overall.
Each page also retains the standard 30-second HTTP timeout.
The byte budget includes ignored discovery fields and error bodies, and no allocation is sized from `total_children`.
An exhausted byte budget fails before another HTTP request is sent.
Room IDs are deduplicated across pages; page and parent identities, child shape, cursor size, empty/control/whitespace cursors, and repeated cursors are checked.
A last page reporting more links than the walk collected is incomplete, including a concurrent addition behind the cursor; reconciliation starts a fresh walk.

Only a complete walk replaces cached membership, including confirmed empty membership.
Any failure or limit keeps the last complete grouping and marks the root `(incomplete; retrying)`; on first failure, rooms remain in provisional Ungrouped.
A failed walk retries from the first page.
Transient failures, including the 60-second walk deadline, wait 30 seconds, then 60, 120, and 240, and stay at 240 seconds.
A walk that exhausts its byte total, its per-page size limit, or its 200-page cap starts at that 240-second cap, because another attempt can transfer up to 16 MiB and hold a worker for 60 seconds.
A complete walk clears the failure count.
Cancelling a walk, or applying a stale result, does not.
`/refresh` retries immediately and clears the failure count, so the next failure starts again at 30 seconds.
A relationship change retries immediately while the count is below that cap, and keeps the count.
At the cap, a relationship change keeps the wait and lets an in-flight walk finish.
That walk's failure keeps its own delay.
If the walk succeeds, one follow-up walk runs immediately so the child change is not dropped.
Further child events during that follow-up use the below-cap path.
Reconnect waits one second for connection stability and preserves failed-read deadlines and failure counts while invalidating membership and re-reading root order.
Root removal aborts the walk immediately, as does a relationship change below the failure cap.
Request IDs reject queued old outcomes even after a rejoin of the same account and room.
Account-filter changes can retain a result only under its originating account's cache key and cannot fulfill another account's navigation.
Older servers without the paged route show the same incomplete state rather than falling back to the silently capped endpoint.
The root marker is always visible; debug display additionally reports the account/space key and failure reason without logging page bodies or cursor values.

### Discovery browsing (PR 3)

`/space [name]` opens a popup of one joined space's direct children (`app/space_children.rs`).
Without an argument it uses the focused space header, then the selected room when it is a space, then that room's sidebar parent.
The command is named for the space it opens rather than for children: from an ordinary room it lists that room and its siblings, which `/children` would misdescribe.
An argument resolves among joined spaces in the active account filter by room ID, canonical alias, title, or name, then by a unique prefix of the title or alias; Tab completes space titles.
The space's account browses it and owns every read and join the popup starts.

The list pages `space/hierarchy` 50 children at a time.
Selecting the last loaded row reads the next page, without enrichment, and appends it by room ID.
A page whose next cursor is one the list already followed is a cycle: paging stops, with the error in the header, until the next walk replaces the list.
The popup stops loading once it holds 1,000 children and says so.
A re-read walks from the first page until it covers the loaded count again, within 16 MiB, 40 pages, and 60 seconds, and replaces the list only when it finishes.
Running out of any of those budgets first is a failure that keeps the last list, never a shorter one.
Pages are checked like the sidebar's: the requested space, valid child room IDs, no more than 50 children, and well-formed cursors that do not repeat.

The first page of every walk sends `enrich=true`.
The server schedules a crawl only when one is due, so a re-read cannot drive homeserver traffic past its freshness window or failure backoff (ADR 0128 decision 2).
The header shows the crawl from the page's `discovery` object: not read yet, queued, reading with rooms and pages so far, complete with its time, stopped early with the limit it hit, failed with an allowlisted reason, or unsupported by the homeserver.
An ended crawl that is past its expiry reads "may be out of date", and one being refreshed says so.

Each row shows the child's title, `[space]` and `(suggested)` markers, and one detail line.
A child in the account's room list is titled from that list and reads "joined": synced state is authoritative, including fields it lacks.
An unjoined child with an `available` discovered summary uses its name, then its canonical alias, then the synced name, then the room ID, and shows its join rule, member count, and the source and time of the answer.
`not_returned`, `forbidden`, and `not_found` have their own wording.
A child with no discovered summary reads "reading the space directory…" while the crawl is queued or running, and "not in the space directory yet" otherwise.
Server-supplied text drops bidirectional controls and control characters before it is drawn.

Enter on a joined child closes the popup and opens that room; on a joined subspace it shows the subspace's children instead.
Enter on an unjoined child opens a preview of that one room, read from `GET …/discovery`.
Until that read answers, the list row's copy of the same summary stands in.
The preview shows name, Matrix ID, canonical alias, topic, member count, join rule, type, encryption, room version, readability, guest access, and withheld fields.
A missing `encryption` reads "unknown (your homeserver did not report it)", never unencrypted.
It also states whether the room is eligible, whether room summaries are supported, and the refresh state, failure, and retry time.
Esc returns to the list; a second Esc closes the popup.

The find shortcut filters the loaded children by title, canonical alias, or room ID, with the conventions of the `/whereami` member filter: case- and accent-insensitive matching, the query in the title, a "K of N loaded children match" line, movement keys that work while the prompt is open, Enter to keep the query, and Esc to clear it before closing.
The server has no search parameter, so the filter covers only loaded rows; with a filter, selecting the last match or pressing Down with no match loads the next page.
A preview keeps the filter for the return to the list, and opening the popup again starts unfiltered.
Browsing never changes the selected timeline.

Enter in the preview joins through the existing `/join` flow.
The request uses the space's account and up to three distinct valid `via` servers from the child link, and the preview says which.
A failed join puts a `matrix.to` link carrying those servers back in the composer, so a retry keeps them.
The popup closes when the join starts; the join flow opens the room once the room list contains it.

| Signal                                                                                   | Read                                                                                                               |
| ---------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| Opening, reopening, explicit refresh                                                     | The list walk, and the preview if one is open; backoff starts over                                                 |
| Reconnect                                                                                | Both; each failing read may skip one backoff window                                                                |
| `room_details.changed` naming `space_hierarchy` for the open space and account           | The list walk                                                                                                      |
| `m.space.child` in the open space                                                        | The list walk                                                                                                      |
| `room_details.changed` naming `discovery` for the previewed room and account             | The preview                                                                                                        |
| `space_hierarchy` for any space of the account while the preview has no unexpired answer | The preview, because a homeserver without room summaries fills it from a crawl of a linking space the server picks |
| A failed or paused crawl's `next_attempt_at`, or a failed summary's                      | One re-read once the deadline passes, clamped to between 5 seconds and 30 minutes                                  |

Successful reads do not poll: the server announces the end of any job a read reported as queued or running.
Failed reads retry after 30 seconds, doubling to four minutes, and notifications respect that backoff.
A crawl deadline whose re-read comes back with the same `next_attempt_at` did not move the crawl (Axon declines to start one when, for example, every child is joined), so the next deadline for that time waits on the same 30-second ladder instead of re-reading every 5 seconds.
A 404 from an older Axon is shown as unavailable from this server and is not retried automatically.
Closing the popup cancels every read and deadline; reopening the same space shows its last rows while it re-reads.
Each list read and preview read carries a request generation, so a late answer for a closed popup, another space, or another previewed room is dropped.

## Verification

The TUI unit suite exercises all five HTTP reads, scoped notifications, source coalescing, independent failures, bounded retries, reconnect, cancellation, and room/account changes.
Formatting tests cover known absence, unknown encryption, homeserver scope and status labels, stale values beside refresh failure, and denial replacing old data.
HTTP tests reject oversized bodies before decoding and keep old-server endpoint failures explicit.
Sidebar HTTP tests cover more than 1,000 children, duplicate links, failed later pages, retry from the beginning, malformed/repeated cursors, byte/page/time budgets, cancellation, invalidation and rejoin races, and account isolation.
Failure-backoff tests cover the transient ladder, the walk deadline, the budget cap, success reset, explicit refresh clearing the count, relationship changes below and at the cap, one follow-up after a capped walk succeeds during a child-link change, reconnect, and account or root removal.
Discovery-browsing tests drive the real HTTP adapter for the enriched first page, appended pages, re-walks after notifications, and joins, and check the request paths, query, and join body.
They cover malformed pages and repeated cursors, backoff with reconnect and refresh, older servers, preview wording for unknown encryption and withheld fields, frame routing by account and room, the fallback crawl, joined rows ignoring discovered fields, crawl deadlines, closing, space-target resolution, and text sanitization.
Run formatting, TUI tests, strict clippy, and both TUI smoke profiles before publication.
The recorded demo opens neither `/whereami` nor `/space`; `docs/demo-coverage.md` records that gap.
