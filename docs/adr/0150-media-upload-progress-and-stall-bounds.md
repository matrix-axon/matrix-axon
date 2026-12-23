# ADR 0150 — Upload progress and stall bounds for media staging

**Status:** Accepted ([PR 1566](https://github.com/matrix-axon/matrix-axon/pull/1566)) and implemented in the web client. The device checks under Verification are recorded on the issue. Tracked in [issue 422](https://github.com/matrix-axon/matrix-axon/issues/422), step 12 of [issue 1213](https://github.com/matrix-axon/matrix-axon/issues/1213).
Delivers the web and shell half of [ADR 0143](0143-stream-staged-media-uploads.md) delivery step 5 ("use browser upload progress on the staging leg, using XHR where necessary").
Replaces the deadlines that [ADR 0149](0149-chunked-shell-request-bodies.md) § 6 left in place for chunked shell uploads.

## Context

The web client stages every file before it sends it: `upload()` in `clients/web/src/media/media-service.ts` posts the picked `File` to `POST /v1/accounts/{id}/media/uploads` with `fetch`.
That request has two total-duration deadlines, and neither can tell a stuck upload from a large one:

- **In a browser,** `uploadTimeoutMs`: 120 s plus an allowance at a 128 KB/s floor (`UPLOAD_MIN_BYTES_PER_MS`).
  It came out of the review of [PR 421](https://github.com/matrix-axon/matrix-axon/pull/421), where a flat 120 s would have aborted a 90 MB upload that was still moving.
  The floor is a guess: a slower link fails while it progresses, and a dead connection is held for up to a quarter of an hour.
- **In the packaged app,** every request also gets the 120 s backstop (`REQUEST_TIMEOUT_MS`, `boundedSignal` in `platform/tauri.ts`), and the shorter bound wins.
  So a shell upload has 120 s in total, whatever its size.
  ADR 0149 measured what that means: a 100 MiB file needs about 0.9 MB/s end to end.

The user also sees nothing while an upload runs, only "Sending…" until it ends.
That is tolerable at 100 MiB on a fast link and not at the 1 GiB that ADR 0143 § 6 aims for ([issue 1211](https://github.com/matrix-axon/matrix-axon/issues/1211), [issue 1563](https://github.com/matrix-axon/matrix-axon/issues/1563)).

The server side is ready.
Staging bounds a body that stops making progress on disk with `media.upload_stall_timeout_secs` instead of a total deadline ([issue 1462](https://github.com/matrix-axon/matrix-axon/issues/1462)).
After an account lookup and a check of the staging budget, its bounds run in sequence (`stage` in `crates/axon-server/src/uploads.rs`), with these defaults:

1. Up to 60 s waiting for a staging writer (`media.upload_request_timeout_secs`), before any of the body is read.
2. The body, with no bound on its length, only 60 s without progress (`media.upload_stall_timeout_secs`).
3. Up to 60 s to flush the file and record it (`media.upload_request_timeout_secs` again).

Each ends with a `503` the client can show.
Staging decodes nothing.
A preview image or a send thumbnail waits for the decoder later, when a send claims it (`check_claimed_preview`, `claim_preview_upload`), under that request's own deadline.
What the server cannot report is a connection that died: a WiFi to cellular handover, a phone that lost signal, a proxy that stopped forwarding.
That is what the client's bound is for, and why a total deadline was added in PR 421: a transfer that never settles holds its slot until the page reloads.

Progress is the blocker on each platform:

- **`fetch` exposes no upload progress.**
  A streamed request body (`duplex: 'half'`) would let the page count the bytes it hands over, but WebKit and Firefox do not support it, and Chromium allows it only over HTTP/2.
- **`XMLHttpRequest` does,** through `upload.onprogress`, in every engine Axon supports, including iOS Safari.
- **The shell's transport has it already.**
  ADR 0149 sends a large `Blob` body to the plugin a 1 MiB chunk at a time, and `write_body` resolves only once the plugin's one-chunk channel has room again.
  So the binding knows how many bytes the request has accepted.

## Decision

### 1. A platform upload transport that reports progress

Add one member to `Platform` (`platform/index.ts`):

```ts
upload(
  url: string,
  init: { headers: Headers; body: Blob; signal?: AbortSignal },
  onProgress: (sent: number, total: number) => void,
): Promise<Response>
```

It keeps `fetch`'s contract where `media-service.ts` relies on it.
It resolves with a `Response` whose status, headers and body are the server's, rejects with a `TypeError` on a network failure, and rejects with the signal's reason when the caller aborts.
`onProgress` reports bytes the transport has taken from the body, which can lead what the server has received by the size of the socket and transport buffers.
It may be called many times, never reports more than `total`, and is never called after the promise settles.
The promise resolves only once the whole response body has been read, on both platforms, so there is one moment at which an upload ends.
Staging's answers are small JSON envelopes, so nothing is lost by not streaming them.

It is always bounded, whatever the caller passes: § 4's watchdog is part of the member, not something a caller has to remember.
Each platform builds its `upload` by wrapping its raw transport (§§ 2–3) in the one watchdog (`platform/upload-watchdog.ts`), and exports only the wrapped function.
On expiry it rejects with a `TimeoutError` `DOMException`.
The caller's `signal` is only for the caller's own reasons to stop, such as a session ending.
The media service passes one that aborts when the session does, since an upload that keeps moving would otherwise outlive it.

The first cause settles the promise, and later ones are ignored: the response, a network failure, the caller's abort or the watchdog's expiry.
The watchdog rejects before it aborts the transport, so the abort or network error that follows does not replace its `TimeoutError`.
A session that ends first rejects with the signal's reason, and is never shown as a stalled upload.

Only media staging uses it.
Everything else, the media downloads included, keeps `fetch`.

### 2. The browser uses `XMLHttpRequest` for this one call

`browserPlatform()` implements `upload` with `XMLHttpRequest`, `upload.onprogress` and `responseType = 'text'`.
The text can be read before `load`, which one engine needs.
Safari 27.3.1 on an iPhone can receive a whole answer over HTTP/1.1 and never report its end, by `fetch` as by `XMLHttpRequest`, so an upload that succeeded would be reported as stalled.
Every `/v1` answer is one JSON object, so the adapter can tell when it has all of one, and uses it if `load` has not followed within 1 s.
`load` resolves with a `Response` built from the status, `getAllResponseHeaders()` and the body; `error` rejects with a `TypeError`; the signal calls `abort()` and rejects with its reason.
`xhr.timeout` stays 0, because § 4's watchdog bounds the request.
Registering an upload listener makes a cross-origin request preflighted, which it already is for its `Authorization` header.

That brings one `XMLHttpRequest` into an otherwise `fetch`-based layer.
The trade is a small adapter, kept beside `browserPlatform()`, against progress in every browser, which nothing else gives.

### 3. The shell reports chunk progress and drops the backstop for uploads

The Tauri platform implements `upload` with `shellFetch` and a progress callback.
For a chunked body, the binding calls it after each `write_body` that resolves `true`, with the bytes written so far.
The body ends at its declared length, with no separate end-of-body signal, so the last of those reports is the moment § 4's response clock starts.
Up to two chunks may still be in the plugin then, one waiting and one being written, and they count among the buffered bytes that clock allows for.

A body at or below `BODY_CHUNK_BYTES` goes in one `send` (ADR 0149 § 2), which resolves only with the response, so the plugin gives no earlier sign that it has taken the bytes.
Such a body reports itself fully sent when that invoke is made.
Its response bound therefore also covers opening a connection, which a browser counts under the stall bound; the plugin gives a connection 10 s.

The plugin resends a chunked request only while none of its body has been taken (ADR 0149 § 7), so progress never goes backwards.

`upload` does not go through `boundedSignal`, so the 120 s backstop no longer cuts a progressing upload off.
ADR 0149 § 6 relies on that backstop to end a body the page stopped writing, because the plugin has no timer of its own.
The watchdog takes its place, and by construction rather than by convention: the raw chunk-progress transport is private to the Tauri platform, and the only `upload` it exposes is the wrapped one (§ 1).
So no caller, present or future, can start a shell upload that nothing will end.
The plugin needs no change.

The plugin can find a connection dead before the watchdog does:

- An HTTP/2 keep-alive ping goes unanswered (ADR 0127: 20 s, then 20 s more), after about 40 s, reported as `KeepAlive`.
- On Linux and Android, the OS gives up on data nobody acknowledged (`TCP_USER_TIMEOUT`, 30 s by `reqwest`'s default), after 31 to 33 s, reported as `TimedOut`.

Those timers belong to the connection, not to the upload, and an upload that keeps moving does not trip them.
The binding rejects with the watchdog's `TimeoutError` for both, so the user sees the same stalled notice, only sooner.
Every other failure stays a `TypeError`.
A link that comes back after 30 to 40 s has therefore already lost its upload in the shell, where a browser's may carry on.

### 4. Bounds: a stall bound while the body moves, a response bound after it

One watchdog, shared by both platforms (§ 1), bounds every upload:

- **Stall: 75 s without progress, while the body is being sent.**
  The clock starts at the request and restarts at every progress report that moved.
  75 s is longer than the server's own 60 s waits that stop the body (a busy staging writer, or a body that stopped), so in those cases the server's `503` arrives first and is shown as it is.
  The client's bound catches only what the server cannot report.
  A slow connection setup or preflight does not use up that 15 s margin.
  The transport cannot pass on the first bytes until the connection is up, and doing so restarts the clock, so the client's 75 s and the server's 60 s start within a network delay of each other.
  Setup has the first 75 s to itself.
- **Response: 180 s after the transport has taken the last byte, for the response headers and the error or success body.**
  After that point the client sees nothing until the server answers, and the server may still have most of its work ahead:
  - **Up to 60 s waiting for a writer.** A body that fits in the socket and HTTP/2 buffers is taken at once, before the server has even taken a writer.
  - **Reading the bytes still in those buffers,** at the link's speed, since § 1's progress counts bytes the transport has taken, not bytes the server has read.
    That is a few MiB at most, but it takes time on a slow link: 4 MiB at 1 Mbit/s is about 34 s.
  - **Up to 60 s to finalise.**
  - **The account lookup and budget check** before the writer wait, which are quick.

  The two fixed waits come to 120 s.
  The other 60 s covers the buffered bytes, the request's own steps and the network: 4 MiB of buffers drains within it on a link of about 0.6 Mbit/s or faster.
  Staging decodes nothing (Context), so no decoder wait belongs here.
  The cost of a longer bound is small: it only applies once the whole body is out, so a connection that dies mid-body is still reported by the 75 s stall bound.

- On expiry the watchdog aborts the transport and rejects with a `TimeoutError`, which the media service reports as a new failure kind, `stalled`, shown as § 5 describes.

The watchdog compares timestamps when it fires, and does not count timer callbacks.
Browsers delay timers in hidden tabs, up to a minute under Chrome's intensive throttling, so a late callback must not count as a stall when progress arrived meanwhile.

A page that was not running at all needs more than that: iOS suspends one in the background, and a laptop sleeps.
It resumes with old timestamps, perhaps before it has handled progress that is already waiting, and its connection may or may not have survived.
Staging has no resume, so a wrong abort costs the whole upload.
So the watchdog also checks regularly while an upload runs, and a long gap between two checks means the page was not running.
After such a gap it does not expire for another 15 s, and progress or a response in that time carries on as usual.
It allows this once until the next progress, so a hidden tab whose timers run once a minute cannot put off the bound forever.
A suspension that leaves more than 15 s of the bound does not use it up, since the bound itself then gives the page that long.

What an aborted upload leaves on the server depends on how far it got (`StagingJob::run`):

- **Before the whole body arrived,** nothing. The body fails, or stalls for 60 s, and the server then removes the file and returns its bytes to the staging budget.
- **After it,** once a writer has taken the upload, the server still finishes and records it.
  The client never learned its ID, so that copy can be neither sent nor deleted, and a Retry cannot send the message twice.
  It counts against `media.max_staged_upload_bytes` until `media.staged_upload_ttl_secs` (24 h) and the next expiry sweep.

The default budget holds four files of the largest size, so a Retry is refused with `staged upload budget is full` only once abandoned and waiting files have filled it.
Today's total deadline can abandon an upload at the same point.
Removing such a copy at once is a server change, [issue 1589](https://github.com/matrix-axon/matrix-axon/issues/1589).

The defaults are the server's defaults, and the client cannot read an operator's settings.
An operator who raises the staging bounds above 60 s gets the server's answer late or not at all, as a `stalled` upload.
That case is rare, so the first version uses fixed numbers.
Advertising the effective bounds, so the client can size its watchdog from them, is [issue 1573](https://github.com/matrix-axon/matrix-axon/issues/1573).

`uploadTimeoutMs` and `UPLOAD_MIN_BYTES_PER_MS` go.
`MEDIA_TRANSFER_TIMEOUT_MS` stays for downloads until [issue 1564](https://github.com/matrix-axon/matrix-axon/issues/1564).
The watchdog takes its two bounds as parameters, so tests drive it with short ones.

### 5. The echo shows progress while the original uploads

`media.upload()` takes an optional `onProgress`.
The timeline store passes one for the original file of a media send, not for its poster, link-preview images or a room avatar, which are small.
It keeps progress in a signal of its own, keyed by the echo's local ID, and does not write it into `events`: rewriting the timeline slice on every progress event would re-render every row.
The signal changes only when the whole percentage changes, and the entry is removed when the upload ends.

While an echo has progress, `EventStatus` shows "Uploading 42%" in place of "Sending…".
A first report that is already the whole file does not count: it measures nothing, and a small body in the shell makes it before any of it has left the device (§ 3).
It switches back to "Sending…" once the original is staged, for the `send-media` call that follows.
A `stalled` failure reads "Upload stalled. Check your connection and retry." and keeps the echo's Retry, which uploads again from the start: staging has no resume.
The status text is not a live region, so a screen reader is not interrupted by every percent.

### 6. Out of scope

- **The asynchronous send route and its status.**
  After staging, the web client still calls the synchronous `send-media`.
  Adopting `send-media/async` and showing the server's send state (ADR 0143 § 3) is issue 1211's, which keeps this change independent of it.
- **Raising the 100 MiB limit:** issue 1211, then issue 1563 for the server's default.
- **Downloads:** issue 1564.
- **Cancelling an upload in progress.**
  A pending echo has no cancel action today (Discard is offered only once a send fails); the watchdog and the page's own lifetime bound an upload.
- **The TUI,** which keeps its synchronous upload and ceiling (ADR 0143 delivery step 6).

## Alternatives considered

- **Keep the size-scaled total deadline, with a lower floor.**
  It still guesses a throughput, still holds a dead connection for the whole budget, and gives no progress.
- **`fetch` with a streamed request body,** counting the bytes the page enqueues.
  Not in WebKit or Firefox, and over HTTP/2 only in Chromium. It may replace § 2's `XMLHttpRequest` once every engine supports it.
- **Progress reported by the server,** from the bytes staging has written to disk, over the live socket.
  It is exact, but it needs a new event and its own rate limit, and it says nothing when the client's connection is the one that died, which is the case the client's bound exists for.
- **A single idle bound** covering the body and the response alike.
  A small body is fully sent before the server takes a writer, so one bound would have to be 180 s for the stall as well, and a dead connection would take three minutes to report.
- **An absolute ceiling on the shell's `upload`,** as a last resort under the watchdog, in place of the 120 s backstop.
  It would have to sit above the slowest upload of the largest file Axon allows, which at 1 GiB is hours, so it would add a total deadline back for almost no protection.
  Making the watchdog part of `upload` (§ 1) gives the guarantee without one.
- **Leaving the watchdog in the media service,** with the platform's `upload` unbounded and every caller trusted to pass a signal the watchdog aborts.
  That was this ADR's first draft. It turns ADR 0149 § 6's guarantee into a convention, which a second caller could break without noticing.
- **Exposing progress through `fetch` in the shell,** as a non-standard `init` field read by `shellFetch`.
  It keeps the `Platform` surface unchanged but hides a different contract behind `fetch`'s type, and the browser would still need § 2.

## Consequences

- An upload that keeps moving is never cut off, at any size and on any platform.
  A dead connection is reported within 75 s while the body is moving, and in the shell often within 30 to 40 s, instead of the 120 s to a quarter hour today.
- The packaged app no longer caps uploads at 120 s, which is the deadline ADR 0149 left for this issue.
- Users see how far a large upload has got.
- One `XMLHttpRequest` adapter joins the browser platform, and `Platform` gains one member, which every platform and test fake implements or inherits from `browserPlatform()`.
  A fake that supplies its own `upload` wraps it in the same watchdog, so tests exercise the bound that production has.
- msw intercepts `XMLHttpRequest` as well as `fetch`, so tests of an upload's outcome keep using it.
  It cannot test progress: the version in use (2.15) sends one `upload` progress event for the whole body, just before the response.
  Progress and the bounds are tested with a fake `XMLHttpRequest` and a fake transport instead, and a test with a slow msw handler must allow for all of its delay counting against the stall bound.
- An upload abandoned after its whole body arrived leaves an unused copy in staging for up to a day, until issue 1589.
- An upload interrupted by a suspended page continues if its connection survived. If not, it fails when the connection reports an error or § 4's bound expires, which is never less than 15 s after the page resumes, unless it is suspended again within those 15 s.
- The client's bounds assume the server's default staging bounds, until issue 1573.
- A connection that dies after the whole body is out takes up to 180 s to report, against 75 s mid-body.

## Delivery

1. This ADR (docs only).
2. One pull request in the web silo (`clients/web`, including the binding in `platform/shell-http.ts`): the `Platform` member, the watchdog, both transports, the echo's progress and their tests.
   ADR 0149 § 6 and ADR 0143 delivery step 5 get a pointer here, and `docs/client-parity.md` an entry.
3. The device checks below, recorded on issue 422.

## Verification

- **Unit tests** (vitest):
  - The watchdog, with fake timers and a fake transport: progress restarts the stall clock, 75 s without progress rejects with a `TimeoutError` and aborts the transport, the 180 s response bound starts when the last byte is taken, and an upload that keeps progressing outlives both the old size-scaled deadline and 120 s.
    A timer callback that fires late after progress has arrived does not abort.
  - A gap in the watchdog's checks: progress within 15 s of the resume keeps the upload, none rejects with a `TimeoutError`, and checks that run once a minute without progress still expire.
    A short suspension long before the bound leaves the 15 s for a later one.
  - The first cause wins: a caller's abort just before the bound rejects with the signal's reason, and an expiry whose abort makes the transport fail still rejects with the `TimeoutError`.
  - The bound cannot be skipped: each platform's exported `upload`, called with no `signal` over a transport that never progresses, rejects with a `TimeoutError` at the stall bound, and in the shell calls the plugin's `cancel`.
    This is the case ADR 0149 § 6 guards against, and it fails if a platform exposes its raw transport.
  - The `XMLHttpRequest` adapter, with a fake `XMLHttpRequest`: progress is forwarded, `load` builds a `Response` with the server's status, headers and body, `error` rejects with a `TypeError`, and an abort calls `abort()` and rejects with the signal's reason.
  - The shell binding: progress after each accepted chunk, none after `write_body` resolves `false`, the response clock starting at the last accepted chunk or at a small body's `send`, and no backstop on `upload` while `fetch` keeps it.
    A connection the plugin found dead rejects with a `TimeoutError`, and any other failure with a `TypeError`.
  - `upload()`'s outcomes keep their kinds (`too_large`, `auth`, `rejected`, `network`), plus `stalled` for a `TimeoutError`.
  - The echo: "Uploading 42%" while the original uploads, "Sending…" for `send-media`, the stalled message with Retry, and no progress for posters and previews.
- **Playwright**, in all three engines against the mock server: a file sends through the new transport, its staged bytes are unchanged (`/__e2e/upload-bytes`), and the echo shows progress.
- **Desktop browser and iPhone Safari,** with a throttled link to a dev server: an upload near 100 MiB that keeps moving shows progress and completes after more than 120 s, and one whose link is cut is reported stalled within about 75 s and sends on Retry.
- **iPhone, in Safari and in the shell:** lock the phone during a large upload, for about 30 s and for about 3 minutes, and record whether the connection survived. The upload either continues or fails: about 15 s after unlocking at the latest for the 3 minute lock during the body, and by the ordinary stall bound for the short one. Retry then sends it.
- **Android emulator and iOS shell:** the same upload outlives the 120 s backstop while it moves, and one whose link is cut is reported stalled, within about 75 s at the latest.
