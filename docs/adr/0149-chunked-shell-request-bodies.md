# ADR 0149 — Send large shell request bodies in chunks

**Status:** Accepted ([PR 1443](https://github.com/matrix-axon/matrix-axon/pull/1443)) and implemented in [PR 1450](https://github.com/matrix-axon/matrix-axon/pull/1450). Tracked in [issue 921](https://github.com/matrix-axon/matrix-axon/issues/921), step 11 of [issue 1213](https://github.com/matrix-axon/matrix-axon/issues/1213).
Amends [ADR 0127](0127-shared-shell-http-client.md) § 3, which sends every request body as one raw invoke payload and leaves streaming uploads out of scope.
Delivers the shell half of [ADR 0143](0143-stream-staged-media-uploads.md) delivery step 5 ("stream slices through the native bridge with backpressure and cancellation").

## Context

The packaged app sends every `/v1` request through the in-repo `axon-http` plugin (ADR 0127).
The binding, `shellFetch` in `clients/web/src/platform/shell-http.ts`, reads the whole body with `request.arrayBuffer()` and hands it to `plugin:axon-http|send` in one invoke.
Media staging (`media-service.ts`, `POST /v1/accounts/{id}/media/uploads`) passes the picked `File` as that body, so an upload crosses the bridge as one buffer the size of the file.

ADR 0127 § 3 expected that to cost one copy of the file.
Device measurements recorded there and in issue 921 show otherwise:

- **Android crashes.**
  Android's WebView cannot read a custom-protocol request body, so Tauri 2.12's IPC never uses the raw path there.
  It falls back to `window.ipc.postMessage`, and `process-ipc-message-fn.js` turns a `Uint8Array` into a JSON array of numbers with `Array.from`.
  On the API 33 emulator (WebView 109), a 95 MiB body grew the renderer from 156 MiB to 929 MiB before Android killed it, and took the app down with it.
  That is below today's 100 MiB upload cap, so it is a live bug and not only a blocker for larger files.
  A 1 MiB body took 1.45 s to reach Rust.
- **iOS survives with several copies.**
  WebKit's custom-protocol fetch and wry's `NSData` to `Vec<u8>` conversion each copy the body.
  With a file near 100 MiB, the Axon process peaked at about 4× the file size and WebContent at about 5.5×, about 1.1 GB across the two.
  That is a risk on 3 GB devices today, and ADR 0143 aims at files up to the homeserver's limit (1 GB on production).

The server side no longer needs the whole file either.
Staging already streams the request body to disk, and ADR 0143 streams the staged file on to the homeserver.
So once the bridge stops copying whole files, nothing between the file picker and the homeserver holds one.

## Decision

### 1. Stream the body through the plugin, not assemble it there

The plugin sends a large body as a streamed request body, fed by chunks the page writes, with backpressure.
It does not collect the chunks into one buffer before sending.

Assembling would fix Android's renderer and still put the whole file in the Axon process, which on iOS already peaks at 4× the file size today.
At ADR 0143's target sizes, a gigabyte in an iOS app process is a jetsam kill.
Streaming holds a few chunks at a time on each side of the bridge.

The cost of streaming is a request that is half-sent when the page goes away or cancels.
The plugin cancels the request, as it does any other (ADR 0127 § 2): HTTP/2 resets the stream, HTTP/1.1 closes the connection.
The staging route already discards an aborted body, because a browser's cancelled upload ends the same way.

### 2. Which bodies are chunked

A body is chunked when the caller passed a `Blob` (a `File` is one) larger than one chunk.
Every other body keeps ADR 0127 § 3's single invoke: JSON, small blobs, and bodies the page already holds as bytes.
That covers every upload, because `media-service.ts` passes the `File` itself as the body.

Chunking applies on every shell platform, not only Android and iOS.
Desktop does not need it for memory, but one path everywhere means desktop runs and tests the same code the phones rely on.

The chunk size starts at 1 MiB and lives in the binding, so device measurements can tune it without a plugin change.
It trades IPC calls (100 for a 100 MiB file) against peak memory (a small multiple of the chunk size).

### 3. Three commands carry a chunked body

- **`open_body(id, length)`** reserves a body slot for request `id`, declaring its length in bytes.
  It is a separate, awaited call because invokes are not ordered across the IPC: on iOS each is its own custom-protocol fetch.
  A `send` or `write_body` that raced ahead of the reservation would find nothing.
- **`send`** works as today, with `length` in its request line and no payload.
  It claims the reserved slot and sends the request with a streamed body whose exact size is `length`, so hyper sends `Content-Length` and not chunked transfer encoding.
  It still resolves with the response's `Head` once headers arrive.
  For an upload that is normally after the last chunk, so the page calls it without awaiting, writes the chunks, then awaits it.
- **`write_body(id, chunk)`** hands the next chunk to the request's body.
  It resolves `true` once the body has accepted the chunk, and holds when the body is full, which is the backpressure.
  The body holds at most one chunk waiting to be sent, besides the one hyper is writing.
  It resolves `false` when the request no longer wants a body: it already has a response, failed, or was cancelled.
  The page then stops writing and awaits `send`, which carries the outcome.
  A server that answers `413` or `401` before reading the whole body is the expected case.
  A chunk past the declared length fails as `other`.

The body ends when the bytes written reach `length`.
A body slot is an entry like any other: `cancel` removes it, it leaves with its webview (ADR 0127 § 2), and it counts in `stats`' live entries, so a leak shows.

The plugin bounds body slots itself, so a bug in the page cannot hold memory or table entries for the life of the app:

- A webview has at most 8 body slots open at once, counted from `open_body` until the request has an outcome (a response head or an error), or is cancelled, or the slot goes unclaimed for 30 s. A body fully written still counts while its request waits for the response. [Issue 1460](https://github.com/matrix-axon/matrix-axon/issues/1460) may extend this to when the request leaves the table. `open_body` refuses a ninth as `other`, with detail `TooManyBodies`. A batch's attachments go out one after another (`sendMediaBatch`), and posters and link-preview images are mostly under one chunk, so a page has one or two open unless sends in several rooms overlap.
- A `length` above 16 GiB is refused as `other`. That is far above any homeserver limit in use (production allows 1 GB). `length` sets `Content-Length` and says when the body ends, and is never used to allocate: what a body holds is bounded by § 3's one waiting chunk, whatever it declares.
- A slot that no `send` claims within 30 s of `open_body` is dropped, as ADR 0127 § 2 forgets an early cancel. The page awaits `open_body` and then calls `send` at once, so only a page that lost track of the request leaves one behind. A `send` that arrives later fails as `other`.

These bound a mistake, not an attacker.
The webview runs the app's own bundle, and its code can already reach any `http` or `https` URL through `send` (ADR 0127 § 8), so a slot gives it nothing new.

### 4. How a chunk crosses the bridge

On iOS, macOS, Windows and Linux, a chunk is the raw invoke payload, with `id` in an invoke header.
That is ADR 0127 § 3's path, at the size of one chunk.

On Android, a chunk travels as a base64 string argument.
The page makes it with `FileReader.readAsDataURL` on the slice, which encodes natively and exists in WebView 109; `Uint8Array.prototype.toBase64` needs Chrome 140.
That is 1.33× the chunk as one string, where the number array is about 3.6× as JSON text, plus a `serde_json::Value` per byte on the Rust side.
`readAsDataURL` returns a `data:` URL, `data:<type>;base64,<payload>`, so the binding sends only what follows the first comma.
The plugin decodes standard base64 with padding, and refuses anything else as `other`, so a prefix that leaked through fails loudly instead of becoming bytes.
The plugin accepts either form on every platform, as `request_body` already accepts raw or JSON.

### 5. The page reads one slice at a time

The binding reads `blob.slice(start, end)` for each chunk and never calls `arrayBuffer()` on the whole body.
It prepares the next slice while the previous write is in flight, and no further ahead.
`new Request(input, init)` is still built for the URL, method and headers, including the `Content-Type` a `File` implies, but its body is never read.

The body's size is read once, before `open_body`, and becomes `length`.
A slice can still fail to read: a `NotReadableError`, or a file that was removed, revoked or shortened after it was picked, which cloud-backed files on phones can do.
A slice that comes back shorter than asked counts as the same failure, since the body could then never reach `length`.
The binding calls `cancel(id)` and rejects `shellFetch` with a `TypeError` whose `cause` is `{ kind: 'other', detail: 'SourceUnreadable' }`, as `fetch` rejects with a `TypeError` for a `Blob` it cannot read.
`media-service.ts` already treats any rejection as a network failure and offers Retry.

### 6. Abort, deadlines and page loss

The caller's signal covers the whole request: the reservation, every write and the response.
An abort calls `cancel(id)`, which drops the slot, the body and the request together, and the binding rejects with the signal's reason (ADR 0127 § 4), whatever a pending `write_body` or `send` reports.
A page that reloads or closes mid-upload leaves its slots and requests to `forget_webview`.

_Since replaced for uploads:_ [ADR 0150](0150-media-upload-progress-and-stall-bounds.md) §§ 3–4 give media staging a stall bound and a response bound in place of both deadlines below, in a watchdog that is part of the platform's `upload`.
Everything else still takes the 120 s backstop.

Deadlines do not change here.
Today's bounds still apply to the whole request: the size-scaled `uploadTimeoutMs` from `media-service.ts`, and the shell's own 120 s backstop (`REQUEST_TIMEOUT_MS` in `platform/tauri.ts`), whichever is shorter.
Both are total durations, and both are shorter than a large upload on a slow link needs.
Replacing them with stall bounds belongs to [issue 422](https://github.com/matrix-axon/matrix-axon/issues/422) and ADR 0143 § 5, which also gives the server's staging route a stall bound in place of its 60 s whole-body limit.
Chunking gives issue 422 what it lacks in the shell: the binding knows how many bytes the body has accepted.

Apart from § 3's 30 s for an unclaimed slot, the plugin has no timer of its own on a body that stops arriving.
It does not need one: the binding is only ever called with a bounded signal (`boundedSignal` in `platform/tauri.ts` always adds the 120 s backstop), so a page that stops writing without cancelling is cancelled by its own deadline.
While the request is open, the server's bound on the staging body applies as well.

### 7. Retries need the body again

ADR 0127 § 7 sends a request again when it never left (`requeue`) or the server refused its stream (`nack`).
That relies on cloning the request, and a streamed body does not clone.

The plugin can still resend a chunked request while none of its body has been taken.
It keeps the body's source outside the request and builds a new request around it for a requeue or a nack in that state.
That covers the requeue fully, because a request waiting behind a connection attempt has written nothing.
On HTTP/2 a refused attempt's body is held by hyper's own task that writes it, which can let go of it only after the error has reached the retry. The retry waits up to 1 s for it, and gives up at once if that attempt took a chunk.
Once hyper has taken the first chunk, a nack or a reset fails the request, and the page's own Retry starts the upload again.
A `POST` is never retried on a reset anyway.

A `307` or `308` redirect of a chunked request fails as `other`, with detail `StreamedRedirect`.
`fetch` would re-read a `Blob` body for the next hop, but the plugin cannot ask the page for the body again, and no `/v1` route redirects an upload.
A `303`, or a `301` or `302` for a `POST`, drops the body as § 1 of ADR 0127 says, since the next hop is a `GET`, and the page's next `write_body` resolves `false`.
A `301` or `302` that keeps the method, as for a `PUT`, would send the body again, so it fails as `StreamedRedirect` too.

## Alternatives considered

- **Assemble the chunks in Rust.**
  Fixes Android's renderer and keeps ADR 0127 § 7's retries, but holds the whole file in the Axon process (§ 1).
- **Raise the size where the shell switches to chunking, or chunk only on Android.**
  iOS needs it too, and a second path only on phones would be the one desktop never exercises.
- **Let `send` carry the first chunk and open the body itself.**
  Saves one call, but a `write_body` that overtook its `send` across the IPC would have no slot to write to, and would have to wait for one with a timeout.
- **A custom URI scheme the webview can `fetch` with a streamed body.**
  ADR 0127 rejected it: Android cannot read a custom-scheme request body at all.
- **The number array in small chunks on Android.**
  Bounded, but nearly three times base64's size, and each byte becomes a `serde_json::Value` in Rust before it becomes a byte.

## Consequences

- An upload's peak memory follows the chunk size on every platform: a few MiB in the renderer and in the Axon process, not several copies of the file.
- Android no longer crashes on a large upload.
  Whether a file at today's 100 MiB cap completes still depends on the deadlines § 6 leaves in place: within the shell's 120 s backstop, 100 MiB needs about 0.9 MB/s end to end, including base64 on Android.
  A slower link fails at the deadline, as it does on iOS and desktop today, until issue 422 makes the deadlines stall-based.
  Larger files follow once issue 1211 raises the limit, which waits on issue 422 too.
- A 100 MiB upload is about 100 IPC calls instead of one. On Android each also pays for base64.
- A chunked request loses ADR 0127 § 7's automatic retry once its body has started. The page's manual Retry covers it.
- The binding can report upload progress in the shell, which `fetch` in WebKit cannot (issue 422).
- The plugin's surface grows by two commands, and its capability file by two entries.

## Delivery

1. This ADR (docs only).
2. One pull request in the web silo (`clients/web`, including `src-tauri`): the plugin's body slots and commands, the binding's chunked path, and their tests.
3. Device verification below, recorded on issue 921.
   Issue 1211 raises the client's upload limit only after it.

## Verification

- **Android emulator** (API 33, WebView 109), with issue 918's kit: a discard server, a DevTools driver and a `ps` sampler.
  A 95 MiB upload completes, and the renderer stays within tens of MiB of its baseline.
  Measure a 100 MiB upload's wall time against the server's own receive time, to choose the chunk size.
  Record the throughput the chunked path reaches on the emulator, so the 120 s backstop's effective ceiling (§ 6) is a measured number.
- **iPhone**, under Instruments: a file near 100 MiB, with Axon and WebContent peaks within a small multiple of the chunk size of their baselines.
- **Desktop**: a 100 MiB upload completes, and `stats` shows no live entries afterwards.
- **Rust tests**, against an in-process server:
  - Chunks arrive in order and the server receives exactly the file, with `Content-Length` set, over HTTP/1.1 and HTTP/2.
  - `write_body` holds while the body is full and resolves once hyper takes a chunk, with a server that reads slowly.
  - A server that answers `413` after reading part of the body resolves `send` with the `413`, and the next `write_body` resolves `false`.
  - A chunk past the declared length fails as `other`; a body that stops short of it is cancelled by the page and leaves nothing behind.
  - A cancel before `send`, mid-body and while a `write_body` is held each release the slot and the request, and the server sees the body end early.
  - `forget_webview` releases a slot whose `send` never arrived.
  - A chunked request waiting behind a cancelled HTTP/2 connection attempt is requeued and succeeds; one refused after its first chunk was taken fails.
  - A `307` from a chunked request fails as `StreamedRedirect`.
  - A base64 chunk and a raw chunk produce the same bytes, and a chunk that still carries its `data:` prefix is refused.
  - A ninth open slot in one webview, and a `length` above 16 GiB, are refused; a slot no `send` claims within 30 s is dropped and counts out of the live entries.
- **Binding tests** (vitest, with a mocked `invoke`):
  - A `Blob` larger than a chunk goes through `open_body`, `send` and `write_body`, and the whole-body `arrayBuffer()` is never called.
  - Smaller bodies and non-`Blob` bodies keep the single `send`.
  - Android chunks are bare base64 strings, with no `data:` prefix, that decode to the slice; the others are raw payloads.
  - A slice that fails to read, or comes back short, calls `cancel` and rejects with a `TypeError` whose cause is `SourceUnreadable`.
  - An abort during a write rejects with the signal's reason and calls `cancel`.
  - `write_body` resolving `false` stops the writes, and the `send` result is returned.
