import { invoke } from '@tauri-apps/api/core'
import {
  asTransportFailure,
  recordTransportVersion,
  type TransportFailure,
} from './transport-report'
import {
  withUploadWatchdog,
  type RawUpload,
  type Upload,
  type UploadProgress,
} from './upload-watchdog'

/**
 * The page's side of the shell's HTTP transport (ADR 0127), the in-repo
 * plugin at `src-tauri/axon-http/`.
 *
 * `tauri-plugin-http` built a new `reqwest` client for every request, so each
 * one paid its own DNS lookup and TCP and TLS handshakes. On networks that cap
 * new connections per device the app stalled for 35 s at a time. The plugin
 * behind this binding holds one pooled client: HTTP/2 to a TLS server, a
 * keep-alive pool for a plain-`http` LAN one.
 *
 * `shellFetch` keeps `fetch`'s contract where callers rely on it:
 *
 * - It resolves with a real `Response` whose headers were set at
 *   construction, so `blob()` carries the `Content-Type`.
 * - A failure rejects with a `TypeError`, whose `cause` is the transport's
 *   `{ kind, detail }`. That is a closed set with no free text, so nothing that
 *   could name a host reaches a trace.
 * - An abort rejects with the signal's own reason, an `AbortError` or a
 *   `TimeoutError`, whatever the Rust side reported and in whichever order the
 *   two arrive. So an abort is never reported as a network failure.
 *
 * It does not keep all of it. The plugin always follows redirects, so a
 * `redirect` mode other than `follow` is refused rather than ignored, and there
 * are no cookies.
 *
 * A `Blob` body larger than [`BODY_CHUNK_BYTES`] (every file upload) crosses
 * the bridge in chunks rather than as one payload (ADR 0149), so an upload
 * holds a chunk or two in the page and in the plugin, not copies of the file.
 */

/** The invoke header that carries the request line (`REQUEST_HEADER` in Rust). */
const REQUEST_HEADER = 'axon-http-request'

/**
 * The invoke header that names the request a raw `write_body` chunk belongs
 * to (`BODY_HEADER` in Rust).
 */
const BODY_HEADER = 'axon-http-body'

/**
 * The size of one chunk of a request body sent in chunks, and the size a
 * `Blob` body must exceed to be sent that way (ADR 0149 § 2).
 *
 * It trades IPC calls (100 for a 100 MiB file) against what an upload holds
 * at once: the chunk being written, the next one read ahead, and on iOS the
 * copies WebKit and wry make of each. Kept here, not in the plugin, so device
 * measurements can tune it alone.
 */
export const BODY_CHUNK_BYTES = 1024 * 1024

/** What `send` resolves with once headers arrive (`Head` in Rust). */
interface Head {
  status: number
  headers: [string, string][]
  url: string
  version: string
  /**
   * `false` when the response is known to be empty and so was never stored:
   * the body is `null`, and there is nothing to read or release.
   */
  body: boolean
}

/** The counters `transport:stats` logs (`Stats` in Rust). */
export interface TransportStats {
  connectionsOpened: number
  requestsSent: number
  retries: { nack: number; fastReset: number; requeue: number }
  resets: number
  liveEntries: number
}

/**
 * Request ids, unique for the life of this page. The plugin keys entries by
 * webview and id and forgets a webview's entries when a page starts loading,
 * so a fresh page may start again from 1. Never reused within a page, so a
 * late `drop_body` or `cancel` can only reach the request it was meant for.
 */
let nextId = 1

/**
 * Release a body nobody read once its stream is collected (ADR 0127 § 2).
 *
 * What is registered is neither the `Response` nor its stream but a plain
 * object only the stream's own `pull` and `cancel` hold, so it lives exactly as
 * long as the stream can still be read. A `Response` and a `ReadableStream` are
 * the engine's objects, and Chromium (WebView2, Android's WebView) drops and
 * recreates the script wrapper of one nothing in script refers to, even while a
 * reader is pulling from it. Registered on the stream, this finalizer fired for
 * 49 of 50 bodies still being read, and the read then failed as `cancelled`.
 *
 * Absent in a webview without the API, where the entry instead waits for the
 * request's signal or the page to go.
 */
const unreadBodies =
  typeof FinalizationRegistry === 'function'
    ? new FinalizationRegistry<number>((id) => {
        void invoke('plugin:axon-http|drop_body', { id }).catch(() => {})
      })
    : null

/**
 * `fetch`, through the shell's transport. `signal` is the one honored.
 *
 * `shellPlatform` decides how a chunk crosses the bridge: Android's IPC has no
 * raw payload, so its chunks go as base64 (ADR 0149 § 4).
 *
 * `onProgress` hears the bytes of the body the plugin has taken: after each
 * chunk it accepts, or all of them at once when the body goes in one invoke,
 * which says nothing more until the response (ADR 0150 § 3).
 */
export async function shellFetch(
  input: RequestInfo | URL,
  init: RequestInit | undefined,
  signal: AbortSignal,
  shellPlatform: string = __AXON_TAURI_PLATFORM__,
  onProgress?: UploadProgress,
): Promise<Response> {
  if (signal.aborted) {
    throw signal.reason
  }
  // Built only to read what the caller asked for in one shape: the URL
  // resolved, the method normalized, forbidden headers already dropped, and
  // a `Content-Type` added for a typed `File` or `Blob`, which reaches the
  // request line for a chunked body too. The body is read from it only when
  // it is not chunked, as bytes whatever form it was given in.
  const request = new Request(input, init)
  if (request.redirect !== 'follow') {
    throw new TypeError(
      `the shell's transport always follows redirects (redirect: "${request.redirect}")`,
    )
  }
  // A large `Blob` goes in chunks, read a slice at a time, and the request's
  // own copy of it is never read. Anything else is one copy of the body, sent
  // as the raw invoke payload rather than a JSON array of numbers (ADR 0127
  // § 3). Empty is no body.
  const chunked = chunkedBody(init)
  const body =
    chunked === null ? new Uint8Array(await request.arrayBuffer()) : null
  if (signal.aborted) {
    throw signal.reason
  }
  const id = nextId++
  const line = encodeURIComponent(
    JSON.stringify({
      id,
      method: request.method,
      url: request.url,
      headers: Array.from(request.headers.entries()),
      ...(chunked === null ? {} : { length: chunked.size }),
    }),
  )
  // Registered before `send`, because a cancel may reach the plugin before
  // `send` does and is remembered there. It stays registered through the body.
  const cancel = () => {
    void invoke('plugin:axon-http|cancel', { id }).catch(() => {})
  }
  signal.addEventListener('abort', cancel, { once: true })

  let head: Head
  try {
    const sending =
      body === null
        ? sendChunked(
            id,
            line,
            chunked!,
            signal,
            shellPlatform === 'android',
            onProgress,
          )
        : invoke<Head>('plugin:axon-http|send', body, {
            headers: { [REQUEST_HEADER]: line },
          })
    if (body !== null) {
      onProgress?.(body.length, body.length)
    }
    head = await untilAborted(sending, signal)
  } catch (error) {
    if (signal.aborted) {
      throw signal.reason
    }
    signal.removeEventListener('abort', cancel)
    throw failure(error)
  }
  // An abort in the microtasks between `send` answering and this line has
  // already run `cancel`, which removed the entry, and the stream's listener
  // below would never hear it. Everything from here to the return is
  // synchronous, so this is the last gap.
  if (signal.aborted) {
    throw signal.reason
  }

  const stream = head.body ? bodyStream(id, signal, cancel) : null
  if (stream === null) {
    signal.removeEventListener('abort', cancel)
  }
  let response: Response
  try {
    response = new Response(stream, {
      status: head.status,
      headers: head.headers,
    })
  } catch {
    // The server answered, with a status `Response` cannot represent
    // (outside 200–599) or a header value it will not take. Neither is a `/v1`
    // answer, so it stays a failure, but one named apart from the network's.
    void stream?.cancel().catch(() => {})
    throw failure({
      kind: 'other',
      detail:
        head.status < 200 || head.status > 599
          ? 'InvalidStatus'
          : 'InvalidHeader',
    })
  }
  return finished(response, head)
}

/**
 * The `detail`s, under `kind: 'other'`, of a connection that stopped
 * answering: the OS gave up on unacknowledged data, or an HTTP/2 keep-alive
 * ping went unanswered (`KEEP_ALIVE_DETAIL` in Rust). A connection that never
 * opened has a kind of its own.
 */
const DEAD_CONNECTION_DETAILS = ['TimedOut', 'KeepAlive']

/**
 * Whether the plugin found the connection dead, which it can do well before
 * the watchdog's bound (ADR 0150 § 3).
 */
function connectionDied(error: unknown): boolean {
  if (!(error instanceof TypeError)) return false
  const cause = asTransportFailure(error.cause)
  return (
    cause?.kind === 'other' &&
    cause.detail !== null &&
    DEAD_CONNECTION_DETAILS.includes(cause.detail)
  )
}

/** The shell's upload transport. Not exported: see `shellUpload`. */
const chunkedUpload: RawUpload = async (
  url,
  { headers, body, signal },
  onProgress,
) => {
  let response: Response
  try {
    response = await shellFetch(
      url,
      { method: 'POST', headers, body },
      signal,
      undefined,
      onProgress,
    )
  } catch (error) {
    // What the watchdog reports for the same dead link, only sooner.
    if (connectionDied(error)) {
      throw new DOMException('The connection stopped answering', 'TimeoutError')
    }
    throw error
  }
  // Read here, inside the watchdog's bound, so that nothing is left of the
  // upload once it resolves.
  return new Response(
    response.body === null ? null : await response.arrayBuffer(),
    { status: response.status, headers: response.headers },
  )
}

/**
 * `Platform.upload` in the shell (ADR 0150 § 3).
 *
 * The plugin has no timer on a body the page stopped writing, and this does
 * not take `boundedSignal`'s backstop, which would cut off an upload that is
 * still moving. The watchdog is what ends one instead, so the transport under
 * it stays private to this file.
 */
export const shellUpload: Upload = withUploadWatchdog(chunkedUpload)

/** The caller's body, when it is a `Blob` large enough to send in chunks. */
function chunkedBody(init: RequestInit | undefined): Blob | null {
  const body = init?.body
  // Not `instanceof`: a test runner's `Blob` and its DOM's are different
  // classes, where a webview has one.
  const blob =
    typeof body === 'object' &&
    body !== null &&
    typeof (body as Blob).slice === 'function' &&
    typeof (body as Blob).size === 'number'
      ? (body as Blob)
      : null
  return blob !== null && blob.size > BODY_CHUNK_BYTES ? blob : null
}

/**
 * A slice that could not be read whole: the file is unreadable, or was
 * removed, revoked or shortened since it was picked, which cloud-backed files
 * on phones can be (ADR 0149 § 5). Shaped as a transport rejection, so
 * `failure` reports it as `other` with this detail.
 */
class SourceUnreadable extends Error {
  readonly kind = 'other'
  readonly detail = 'SourceUnreadable'
}

/**
 * Send a request whose body goes in chunks (ADR 0149 § 3): reserve the body,
 * send without waiting, write the chunks, then wait for the outcome.
 *
 * `open_body` is awaited, since invokes are not ordered across the IPC and a
 * `send` or `write_body` that overtook it would find no body. `send` usually
 * answers after the last chunk, but a server that refuses early (a `413`)
 * answers sooner, and the plugin then turns the next write away.
 */
async function sendChunked(
  id: number,
  line: string,
  blob: Blob,
  signal: AbortSignal,
  base64: boolean,
  onProgress: UploadProgress | undefined,
): Promise<Head> {
  await invoke('plugin:axon-http|open_body', { id, length: blob.size })
  // An abort while the body was being reserved has already sent `cancel`,
  // which dropped the slot or will refuse it: there is nothing to send.
  if (signal.aborted) {
    throw signal.reason
  }
  const sending = invoke<Head>('plugin:axon-http|send', new Uint8Array(), {
    headers: { [REQUEST_HEADER]: line },
  })
  // Awaited below; a rejection while the chunks are written is not unhandled.
  sending.catch(() => {})
  try {
    await writeChunks(id, blob, signal, base64, onProgress)
  } catch (error) {
    // A slice the page could not read, or a write the plugin refused: the
    // body can never reach its length, so the request goes now.
    void invoke('plugin:axon-http|cancel', { id }).catch(() => {})
    throw error
  }
  return sending
}

/**
 * Write `blob` to request `id`'s body a chunk at a time, reading the next
 * slice while the previous write is in flight, and no further ahead. Stops
 * when the plugin says the request wants no more, or the caller aborted:
 * either way `send` carries the outcome.
 */
async function writeChunks(
  id: number,
  blob: Blob,
  signal: AbortSignal,
  base64: boolean,
  onProgress: UploadProgress | undefined,
): Promise<void> {
  const read = (start: number) => {
    const end = Math.min(start + BODY_CHUNK_BYTES, blob.size)
    const slice = base64
      ? readBase64(blob, start, end)
      : readRaw(blob, start, end)
    // Awaited on the next round; a failure while a write is in flight is not
    // unhandled.
    slice.catch(() => {})
    return slice
  }
  let next: Promise<Uint8Array | string> | null = read(0)
  for (let start = 0; next !== null; start += BODY_CHUNK_BYTES) {
    const chunk: Uint8Array | string = await next
    const following = start + BODY_CHUNK_BYTES
    next = following < blob.size ? read(following) : null
    if (signal.aborted) {
      return
    }
    const accepted =
      typeof chunk === 'string'
        ? await invoke<boolean>('plugin:axon-http|write_body', { id, chunk })
        : await invoke<boolean>('plugin:axon-http|write_body', chunk, {
            headers: { [BODY_HEADER]: String(id) },
          })
    if (!accepted) {
      return
    }
    onProgress?.(Math.min(following, blob.size), blob.size)
  }
}

/** Bytes `start` to `end` of `blob`, all of them, as a raw payload. */
async function readRaw(
  blob: Blob,
  start: number,
  end: number,
): Promise<Uint8Array> {
  let buffer: ArrayBuffer
  try {
    buffer = await blob.slice(start, end).arrayBuffer()
  } catch {
    throw new SourceUnreadable()
  }
  if (buffer.byteLength !== end - start) {
    throw new SourceUnreadable()
  }
  return new Uint8Array(buffer)
}

/**
 * Bytes `start` to `end` of `blob` as bare base64, for Android (ADR 0149
 * § 4). `readAsDataURL` encodes natively, and is in WebView 109, where
 * `Uint8Array.prototype.toBase64` needs Chrome 140. Its answer is a `data:`
 * URL, so only what follows the first comma is sent; the plugin refuses
 * anything that is not plain base64.
 */
function readBase64(blob: Blob, start: number, end: number): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => {
      const url = reader.result
      const comma = typeof url === 'string' ? url.indexOf(',') : -1
      const payload = comma === -1 ? '' : (url as string).slice(comma + 1)
      // A short slice is the same failure as a short read of bytes. The
      // length the payload decodes to is exact, padding counted: the encoded
      // length alone misses a shortfall of a byte or two in a slice whose
      // size is not one more than a multiple of 3, as the last one may be.
      if (decodedLength(payload) === end - start) {
        resolve(payload)
      } else {
        reject(new SourceUnreadable())
      }
    }
    reader.onerror = () => {
      reject(new SourceUnreadable())
    }
    reader.readAsDataURL(blob.slice(start, end))
  })
}

/** The number of bytes padded base64 `payload` decodes to, or -1 if it is
 * not a whole number of 4-character groups. */
function decodedLength(payload: string): number {
  if (payload.length % 4 !== 0) {
    return -1
  }
  const padding = payload.endsWith('==') ? 2 : payload.endsWith('=') ? 1 : 0
  return (payload.length / 4) * 3 - padding
}

/**
 * `response` with what its constructor cannot set: the final `url` after
 * redirects, which `clone()` would otherwise drop again, and the version.
 */
function finished(response: Response, head: Head): Response {
  Object.defineProperty(response, 'url', { value: head.url })
  recordTransportVersion(response, head.version)
  const clone = response.clone.bind(response)
  Object.defineProperty(response, 'clone', {
    value: () => finished(clone(), head),
  })
  return response
}

/**
 * The body as a pull stream, so `ReadableStream` backpressure reaches the
 * socket: each `pull` asks the plugin for one chunk.
 *
 * Each frame is a chunk with a trailing `0`, or the single byte `1` at the end
 * of the body, so a chunk may be empty.
 */
function bodyStream(
  id: number,
  signal: AbortSignal,
  cancel: () => void,
): ReadableStream<Uint8Array> {
  // The finalizer's target (see `unreadBodies`). `settle` refers to it, so the
  // stream's `pull` and `cancel` keep it alive for as long as the stream is.
  const token = {}
  let done = false
  let controller: ReadableStreamDefaultController<Uint8Array> | null = null
  const settle = () => {
    done = true
    signal.removeEventListener('abort', onAbort)
    signal.removeEventListener('abort', cancel)
    unreadBodies?.unregister(token)
  }
  // `cancel` above tells the plugin. This fails the reader now, with the
  // signal's reason, rather than when the plugin's answer arrives.
  const onAbort = () => {
    if (done) {
      return
    }
    done = true
    signal.removeEventListener('abort', onAbort)
    unreadBodies?.unregister(token)
    controller?.error(signal.reason)
  }
  const stream = new ReadableStream<Uint8Array>({
    start(started) {
      controller = started
      signal.addEventListener('abort', onAbort, { once: true })
    },
    async pull(pulled) {
      let frame: ArrayBuffer
      try {
        frame = await invoke<ArrayBuffer>('plugin:axon-http|read_body', { id })
      } catch (error) {
        if (!done) {
          settle()
          pulled.error(failure(error))
        }
        return
      }
      if (done) {
        return
      }
      const bytes = new Uint8Array(frame)
      if (bytes.length === 0) {
        // Not a frame the plugin sends: the entry is in no known state, so
        // release it rather than read on.
        settle()
        void invoke('plugin:axon-http|drop_body', { id }).catch(() => {})
        pulled.error(failure({ kind: 'other', detail: null }))
        return
      }
      if (bytes[bytes.length - 1] !== 0) {
        // The end, and the plugin has already let the entry go.
        settle()
        pulled.close()
        return
      }
      pulled.enqueue(bytes.subarray(0, bytes.length - 1))
    },
    cancel() {
      if (done) {
        return
      }
      settle()
      void invoke('plugin:axon-http|drop_body', { id }).catch(() => {})
    },
  })
  unreadBodies?.register(token, id, token)
  return stream
}

/**
 * `work`, or the signal's reason as soon as it fires, whichever is first. The
 * listener goes when `work` settles, so a later abort rejects nothing.
 */
function untilAborted<T>(work: Promise<T>, signal: AbortSignal): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(signal.reason)
    signal.addEventListener('abort', onAbort, { once: true })
    work.then(
      (value) => {
        signal.removeEventListener('abort', onAbort)
        resolve(value)
      },
      (error: unknown) => {
        signal.removeEventListener('abort', onAbort)
        reject(error)
      },
    )
  })
}

/**
 * The transport's rejection as the `TypeError` `fetch` promises, with the
 * category on its `cause`. A rejection that is not one of the transport's own
 * (an ACL denial, a command the shell does not have) is `other`: its text is
 * the invoke layer's and names no host, so it is logged for whoever is
 * debugging, and kept out of the error itself.
 */
function failure(error: unknown): TypeError {
  let cause: TransportFailure | null = asTransportFailure(error)
  if (cause === null) {
    console.warn(
      "the shell's transport rejected a call",
      typeof error === 'string' ? error : String(error),
    )
    cause = { kind: 'other', detail: null }
  }
  return new TypeError(`the shell's transport failed (${cause.kind})`, {
    cause,
  })
}

/**
 * Swap in fresh clients after resume (ADR 0127 § 6). In-flight requests finish
 * on the old ones, and the origins known to speak HTTP/2 are kept.
 */
export function resetShellTransport(): Promise<void> {
  return invoke<void>('plugin:axon-http|reset')
}

/** The transport's counters, which persist across a reset. */
export function shellTransportStats(): Promise<TransportStats> {
  return invoke<TransportStats>('plugin:axon-http|stats')
}
