# ADR 0150 — Upload progress and stall bounds for media staging

**Status:** Proposed. Tracked in [issue 422](https://github.com/matrix-axon/matrix-axon/issues/422), step 12 of [issue 1213](https://github.com/matrix-axon/matrix-axon/issues/1213).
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
Its bounds run in sequence, with these defaults:

1. Up to 60 s waiting for a staging writer (`media.upload_request_timeout_secs`), before any of the body is read.
2. The body, with no bound on its length, only 60 s without progress (`media.upload_stall_timeout_secs`).
3. Up to 60 s to finalise the file (`media.upload_request_timeout_secs` again), plus the preview decoder's wait for a preview image.

Each ends with a `503` the client can show.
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
  init: { headers: Headers; body: Blob; signal: AbortSignal },
  onProgress: (sent: number, total: number) => void,
): Promise<Response>
```

It keeps `fetch`'s contract where `media-service.ts` relies on it.
It resolves with a `Response` whose status, headers and body are the server's, rejects with a `TypeError` on a network failure, and rejects with the signal's reason on an abort.
`onProgress` reports bytes the transport has taken from the body, which can lead what the server has received by the size of the socket and transport buffers.
It may be called many times, never reports more than `total`, and is never called after the promise settles.

Only media staging uses it.
Everything else, the media downloads included, keeps `fetch`.

### 2. The browser uses `XMLHttpRequest` for this one call

`browserPlatform()` implements `upload` with `XMLHttpRequest`, `upload.onprogress` and `responseType = 'blob'`.
`load` resolves with a `Response` built from the status, `getAllResponseHeaders()` and the body; `error` rejects with a `TypeError`; the signal calls `abort()` and rejects with its reason.
`xhr.timeout` stays 0, because § 4's bounds live in the media service.
Registering an upload listener makes a cross-origin request preflighted, which it already is for its `Authorization` header.

That brings one `XMLHttpRequest` into an otherwise `fetch`-based layer.
The trade is a small adapter, kept beside `browserPlatform()`, against progress in every browser, which nothing else gives.

### 3. The shell reports chunk progress and drops the backstop for uploads

The Tauri platform implements `upload` with `shellFetch` and a progress callback.
For a chunked body, the binding calls it after each `write_body` that resolves `true`, with the bytes written so far.
A body at or below `BODY_CHUNK_BYTES` goes in one `send` (ADR 0149 § 2), and reports itself fully sent once that invoke is made.
The plugin resends a chunked request only while none of its body has been taken (ADR 0149 § 7), so progress never goes backwards.

`upload` does not go through `boundedSignal`, so the 120 s backstop no longer cuts a progressing upload off.
ADR 0149 § 6 relies on that backstop to end a body the page stopped writing, because the plugin has no timer of its own.
That still holds: `media-service.ts` is the only caller, and it always passes a signal that § 4's watchdog aborts.
The plugin needs no change.

### 4. Bounds: a stall bound while the body moves, a response bound after it

The media service owns the deadlines, for both platforms, with one watchdog per upload:

- **Stall: 75 s without progress, while the body is being sent.**
  The clock starts at the request and restarts at every progress report that moved.
  75 s is longer than the server's own 60 s waits that stop the body (a busy staging writer, or a body that stopped), so in those cases the server's `503` arrives first and is shown as it is.
  The client's bound catches only what the server cannot report.
- **Response: 135 s after the last byte, for the response headers and the error or success body.**
  A small body fits in the socket buffers and is fully sent at once, before the server has even taken a writer.
  The server can then spend up to 60 s waiting for a writer and up to 60 s finalising, so the bound covers both with a margin.
- On expiry the watchdog aborts with a `TimeoutError`, and the upload fails with a new failure kind, `stalled`, which § 5 shows.

The watchdog compares timestamps when it fires, and does not count timer callbacks.
Browsers delay timers in hidden tabs, up to a minute under Chrome's intensive throttling, so a late callback must not count as a stall when progress arrived meanwhile.
A page that iOS suspended resumes with old timestamps and aborts at once, which is right: iOS has usually closed the connection by then.

The defaults are the server's defaults, and the client cannot read an operator's settings.
An operator who raises the staging bounds above 60 s gets the server's answer late or not at all, as a `stalled` upload.
That case is rare enough not to need the bounds advertised.

`uploadTimeoutMs` and `UPLOAD_MIN_BYTES_PER_MS` go.
`MEDIA_TRANSFER_TIMEOUT_MS` stays for downloads until [issue 1564](https://github.com/matrix-axon/matrix-axon/issues/1564).
The media service's `transferTimeoutMs` test seam gains a sibling for these two bounds.

### 5. The echo shows progress while the original uploads

`media.upload()` takes an optional `onProgress`.
The timeline store passes one for the original file of a media send, not for its poster, link-preview images or a room avatar, which are small.
It keeps progress in a signal of its own, keyed by the echo's local ID, and does not write it into `events`: rewriting the timeline slice on every progress event would re-render every row.
The signal changes only when the whole percentage changes, and the entry is removed when the upload ends.

While an echo has progress, `EventStatus` shows "Uploading 42%" in place of "Sending…".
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
  A small body is fully sent before the server takes a writer, so one bound would have to be 135 s for the stall as well, and a dead connection would take more than two minutes to report.
- **Exposing progress through `fetch` in the shell,** as a non-standard `init` field read by `shellFetch`.
  It keeps the `Platform` surface unchanged but hides a different contract behind `fetch`'s type, and the browser would still need § 2.

## Consequences

- An upload that keeps moving is never cut off, at any size and on any platform.
  A dead connection is reported within 75 s while the body is moving, instead of the 120 s to a quarter hour today.
- The packaged app no longer caps uploads at 120 s, which is the deadline ADR 0149 left for this issue.
- Users see how far a large upload has got.
- One `XMLHttpRequest` adapter joins the browser platform, and `Platform` gains one member, which every platform and test fake implements or inherits from `browserPlatform()`.
- msw intercepts `XMLHttpRequest` as well as `fetch`, so the existing upload tests should keep working through the new transport. Delivery confirms it.
- The client's bounds assume the server's default staging bounds.

## Delivery

1. This ADR (docs only).
2. One pull request in the web silo (`clients/web`, including the binding in `platform/shell-http.ts`): the `Platform` member, both transports, the watchdog, the echo's progress and their tests.
   ADR 0149 § 6 and ADR 0143 delivery step 5 get a pointer here, and `docs/client-parity.md` an entry.
3. The device checks below, recorded on issue 422.

## Verification

- **Unit tests** (vitest):
  - The watchdog, with fake timers and a fake transport: progress restarts the stall clock, 75 s without progress aborts as `stalled`, the response bound starts at the last byte, and an upload that keeps progressing outlives both the old size-scaled deadline and 120 s.
    A timer callback that fires late after progress has arrived does not abort.
  - The `XMLHttpRequest` adapter, with a fake `XMLHttpRequest`: progress is forwarded, `load` builds a `Response` with the server's status, headers and body, `error` rejects with a `TypeError`, and an abort calls `abort()` and rejects with the signal's reason.
  - The shell binding: progress after each accepted chunk, none after `write_body` resolves `false`, a small body reported fully sent, and no backstop on `upload` while `fetch` keeps it.
  - `upload()`'s outcomes keep their kinds (`too_large`, `auth`, `rejected`, `network`), plus `stalled`.
  - The echo: "Uploading 42%" while the original uploads, "Sending…" for `send-media`, the stalled message with Retry, and no progress for posters and previews.
- **Playwright**, in all three engines against the mock server: a file sends through the new transport, its staged bytes are unchanged (`/__e2e/upload-bytes`), and the echo shows progress.
- **Desktop browser and iPhone Safari,** with a throttled link to a dev server: an upload near 100 MiB that keeps moving shows progress and completes after more than 120 s, and one whose link is cut is reported stalled within about 75 s and sends on Retry.
- **Android emulator and iOS shell:** the same upload outlives the 120 s backstop while it moves.
