import createClient, { type Client, type Middleware } from 'openapi-fetch'
import type { AuthProvider } from '../auth/provider'
import {
  perfTraceRequest,
  type FailureKind,
  type RequestOutcome,
  type RequestTrace,
} from '../perf'
import { browserPlatform, type Platform } from '../platform'
import {
  transportFailureOf,
  transportVersion,
} from '../platform/transport-report'
import {
  BACKUP_COVERAGE_PATH,
  BACKUP_COVERAGE_TIMEOUT_MS,
  BACKUP_IMPORT_PATH,
  BACKUP_IMPORT_TIMEOUT_MS,
  ENCRYPTION_RECOVERY_PATH,
  ENCRYPTION_RECOVERY_TIMEOUT_MS,
} from './encryption-recovery'
import type { paths } from './schema'

/**
 * The typed API client over the generated schema (`pnpm gen:api`). Every
 * success body is the `{ data: … }` envelope and every error body the
 * `{ error: { code, message } }` envelope, exactly as the spec declares them —
 * no unwrapping magic here, so what callers see matches the wire.
 */
export type ApiClient = Client<paths>

/** The error envelope every non-2xx `/v1` response carries. */
export interface ErrorEnvelope {
  error: { code: string; message: string }
}

/**
 * The deadline on every typed `/v1` call.
 *
 * A `fetch` has no timeout of its own: it settles when the transport settles,
 * and a TCP connection whose path has gone away does not settle. On iOS a
 * WiFi→cell handover leaves exactly that — the old connection is bound to an
 * interface with no route, no FIN or RST is ever exchanged, and a request
 * issued across the switch hangs until the OS gives up, which can be minutes
 * or never.
 *
 * That is the difference between the two failure shapes callers already
 * handle. A *rejected* request is fine everywhere: `rooms.ts` clears `loading`
 * in a `finally` and `timeline.ts` catches into `error`, so the UI shows a
 * failure and a retry. A request that never settles clears nothing, and the
 * room list sits on "Loading rooms…" or a room on "Loading messages…" until
 * the app is relaunched — the iPhone report this deadline exists to end.
 *
 * Deliberately *longer* than the 15 s the QR flows already impose on their own
 * calls (`stores/matrix-oauth-qr.ts`), so a call site that brought its own
 * deadline always wins the race and keeps its own failure classification. This
 * is the floor under everything that brought none, not a latency budget.
 *
 * It is *not* the deadline on calls that axon itself bounds more loosely:
 * those wait past axon's own timeout instead (see [`AXON_DEADLINES_MS`]).
 *
 * **Not** `platform/tauri.ts`'s `REQUEST_TIMEOUT_MS`, which is a different
 * bound for a different reason and deliberately much longer (120 s). That one
 * is a resource backstop on every shell `fetch`, media transfers included, so
 * a blackholed server cannot retain a download permit for the session; it has
 * to be generous enough for a large attachment on a slow link. This one is a
 * UX deadline on the JSON API alone — nothing it covers is a transfer. On a
 * packaged build both apply and the shorter one decides, which is the
 * intended order. Media is untouched by this constant either way:
 * `media/media-service.ts` fetches bytes directly rather than through this
 * client.
 */
export const API_REQUEST_TIMEOUT_MS = 20_000

/**
 * How long a call waits past axon's own deadline for it: time for axon's work
 * around the homeserver call, and for its answer to come back.
 */
const PAST_AXON_MS = 5_000

type HttpMethod = 'get' | 'put' | 'post' | 'delete' | 'patch'

/** A typed `/v1` route as `"<METHOD> <schema path>"`. */
export type RouteKey = {
  [P in keyof paths]: {
    [M in HttpMethod]: [NonNullable<paths[P][M]>] extends [never]
      ? never
      : `${Uppercase<M>} ${P}`
  }[HttpMethod]
}[keyof paths]

/** Per-route deadlines, in ms, that replace `API_REQUEST_TIMEOUT_MS`. */
export type RouteDeadlines = Readonly<Partial<Record<RouteKey, number>>>

// axon's default timeouts for the calls below, from
// `crates/axon-core/src/config.rs`. An operator can raise them, and the client
// cannot follow until axon advertises its own (issue 899).
/** `default_send_mutation_timeout_secs`: sends, edits, redactions, reactions. */
const AXON_SEND_MUTATION_MS = 30_000
/**
 * `default_read_receipt_timeout_secs`, and the fixed bound on a whole
 * `POST /v1/rooms/read` (`crates/axon-api/src/routes/ephemeral.rs`).
 */
const AXON_READ_RECEIPT_MS = 30_000
/**
 * `default_room_entry_timeout_secs`: join, knock, create, DM, leave, forget,
 * and the two reads that can federate, profile lookups and directory searches.
 */
const AXON_ROOM_ENTRY_MS = 30_000
/** `default_media_upstream_upload_timeout_secs`: media sends, avatar sets (room and account). */
const AXON_UPSTREAM_UPLOAD_MS = 60_000
/**
 * How long axon waits for one of the account's preview-send slots before it
 * answers 503 (`crates/axon-api/src/routes/bundled_previews.rs`).
 */
const AXON_PREVIEW_SLOT_MS = 5_000
/**
 * The longest a synchronous `send-media` can take (ADR 0142 § 8): a client
 * thumbnail's 5 s of preparation, the original's upload, the thumbnail's
 * 10 s upload, and the 30 s event send, 105 s with the defaults. A send that
 * carries link previews first waits for a preview slot, as a text send with
 * them does (`AXON_PREVIEW_SEND_MS`).
 *
 * Today's server keeps the upload and the event send under one upload bound
 * and pauses it for the thumbnail work, so it ends sooner, near 80 s; the
 * separate bounds arrive with issue 1243. Waiting for the sum covers both,
 * and lets the server answer a slow send rather than the client hanging up
 * on one that may still land. A send that outlasts even this is retried with
 * its `txn_id`, which joins it or returns its event (ADR 0142 § 4).
 *
 * With `PAST_AXON_MS` this is 115 s, inside the packaged shells' 120 s
 * backstop on every `fetch` (`REQUEST_TIMEOUT_MS`, `platform/tauri.ts`).
 */
const AXON_SEND_MEDIA_MS =
  AXON_PREVIEW_SLOT_MS +
  5_000 +
  AXON_UPSTREAM_UPLOAD_MS +
  10_000 +
  AXON_SEND_MUTATION_MS
/**
 * Homeserver link-preview generation: one fixed deadline covers connecting
 * and every request (`crates/axon-sync/src/preview_generation.rs`).
 */
const AXON_PREVIEW_GENERATION_MS = 25_000

/**
 * A Matrix-link card's event read (ADR 0138 § 3): axon waits up to 5 s for
 * capacity, then bounds the homeserver request at 15 s
 * (`crates/axon-sync/src/linked_event.rs`).
 */
const AXON_LINKED_EVENT_MS = 5_000 + 15_000

/**
 * The calls axon bounds more loosely than `API_REQUEST_TIMEOUT_MS`, each given
 * axon's deadline plus `PAST_AXON_MS` (issues 872 and 879).
 *
 * Under the 20 s floor the client hung up first. Axon then dropped the call,
 * so the user saw the client's own timeout instead of axon's answer, and the
 * homeserver gate never heard that the homeserver was slow (ADR 0122 step 2).
 * Waiting past axon's deadline lets axon's timeout fire, answer with a `504`
 * and report to the gate. A server-side guard that reported an abandoned call
 * as a timeout was considered there and rejected.
 *
 * Calls axon bounds at 20 s or less keep the floor: typing (10 s), and
 * invite, kick, ban and the room-settings writes (15 s). So do most reads,
 * which axon bounds at 20 s or less (search at 10 s) or not at all. Two reads
 * are listed: a profile lookup or a directory search can reach another
 * homeserver over federation, so axon runs both under its room-entry timeout.
 *
 * `POST …/send` takes the send-mutation timeout here. A send that bundles
 * link previews runs under the upload timeout instead, and takes
 * {@link AXON_PREVIEW_SEND_MS}.
 */
export const AXON_DEADLINES_MS: RouteDeadlines = {
  [`POST ${ENCRYPTION_RECOVERY_PATH}`]: ENCRYPTION_RECOVERY_TIMEOUT_MS,
  [`GET ${BACKUP_COVERAGE_PATH}`]: BACKUP_COVERAGE_TIMEOUT_MS,
  [`POST ${BACKUP_IMPORT_PATH}`]: BACKUP_IMPORT_TIMEOUT_MS,
  // The policy write can drain requests (30 s), recompute impact (30 s),
  // stop the sync task (35 s), then retire the old SDK client (15 s).
  'GET /v1/accounts/{account_id}/exclude_insecure_devices/impact':
    30_000 + PAST_AXON_MS,
  'PUT /v1/accounts/{account_id}/exclude_insecure_devices':
    110_000 + PAST_AXON_MS,
  // The receipt route also accepts preview-aware text, so use the upper bound.
  'POST /v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}':
    AXON_UPSTREAM_UPLOAD_MS + AXON_PREVIEW_SLOT_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/send':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/send-sticker':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/polls':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/votes':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/end':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'PUT /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'DELETE /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}/reactions':
    AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/read':
    AXON_READ_RECEIPT_MS + PAST_AXON_MS,
  'POST /v1/rooms/read': AXON_READ_RECEIPT_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms': AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/dm': AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/join':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/knock':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/leave':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/forget':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'GET /v1/accounts/{account_id}/users/{user_id}/profile':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  'GET /v1/accounts/{account_id}/directory/public_rooms':
    AXON_ROOM_ENTRY_MS + PAST_AXON_MS,
  // Verifying a user can create the DM and then sends into it. Axon sets no
  // deadline of its own here, and hanging up between the two would leave the
  // other person with a request that Axon has forgotten.
  'POST /v1/accounts/{account_id}/verify':
    AXON_ROOM_ENTRY_MS + AXON_SEND_MUTATION_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/rooms/{room_id}/send-media':
    AXON_SEND_MEDIA_MS + PAST_AXON_MS,
  'PUT /v1/accounts/{account_id}/rooms/{room_id}/avatar':
    AXON_UPSTREAM_UPLOAD_MS + PAST_AXON_MS,
  'PUT /v1/accounts/{account_id}/profile/avatar':
    AXON_UPSTREAM_UPLOAD_MS + PAST_AXON_MS,
  'POST /v1/accounts/{account_id}/link-previews/generate':
    AXON_PREVIEW_GENERATION_MS + PAST_AXON_MS,
  'GET /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}':
    AXON_LINKED_EVENT_MS + PAST_AXON_MS,
}

/**
 * A `POST …/send` that carries `url_previews`, even `[]`: axon runs it as a
 * preview send, under its upload timeout, after waiting for a slot when a
 * thumbnail is attached (`bundled_previews.rs`, ADR 0132 § 6). Sizing it as an
 * ordinary send would hang up on a slow one and report a send that may yet
 * land as an unknown outcome. An edit that carries them is bounded the same
 * way (§ 8).
 */
export const AXON_PREVIEW_SEND_MS =
  AXON_PREVIEW_SLOT_MS + AXON_UPSTREAM_UPLOAD_MS + PAST_AXON_MS

const PREVIEW_ROUTES: ReadonlySet<string> = new Set([
  'POST /v1/accounts/{account_id}/rooms/{room_id}/send',
  'PUT /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}',
])

/** Whether a `/send` or edit request's JSON body carries `url_previews`. */
async function carriesPreviews(request: Request): Promise<boolean> {
  try {
    const body: unknown = JSON.parse(await request.clone().text())
    return (
      typeof body === 'object' &&
      body !== null &&
      (body as { url_previews?: unknown }).url_previews != null
    )
  } catch {
    return false
  }
}

/** One request's deadline: its route's entry in `routes`, else `timeoutMs`. */
function deadlineMs(
  method: string,
  schemaPath: string,
  timeoutMs: number,
  routes: RouteDeadlines,
): number {
  const key = `${method.toUpperCase()} ${schemaPath}` as RouteKey
  return routes[key] ?? timeoutMs
}

/**
 * The same request with `timeoutMs` added to whatever deadline it already had.
 *
 * `Request.signal` is read-only, so the signal has to be attached by rebuilding
 * the request — the body and headers carry over from `request`. The caller's
 * own signal is *combined* rather than replaced: the QR stores pass one per
 * call (`signal:` in their `api.GET`/`api.POST` options) and aborting on their
 * terms is how they tell their own timeout apart from a transport failure.
 *
 * `platform/tauri.ts`'s `boundedSignal` composes the same two bounds, but it
 * cannot be shared: it attaches through `init.signal`, because the http
 * plugin never consults `input.signal`, and importing it here would pull the
 * Tauri plugin into the browser bundle. This runs a layer above the transport,
 * where the only handle on the request is the `Request` itself.
 */
function withDeadline(request: Request, deadline: AbortSignal | null): Request {
  if (deadline === null) {
    return request
  }
  return new Request(request, {
    signal: AbortSignal.any([request.signal, deadline]),
  })
}

/**
 * `work`, but rejecting as soon as `deadline` fires.
 *
 * The deadline has to cover **`auth.getToken()` as well as the request**, and
 * that is not a refinement — it is the difference between the bound working
 * and not existing at all. `getToken()` may itself go to the network: the
 * OAuth provider refreshes an access token near expiry by POSTing the token
 * endpoint (`auth/oauth.tsx`). Attaching a signal to the outgoing request
 * *after* awaiting the token leaves that await unbounded, so on a dead path
 * the middleware never returns, `fetch` is never called, no timer is ever
 * created, and the request hangs forever with a deadline that was never
 * reached. Starting the clock first and racing the token against it closes
 * that.
 *
 * The listener is removed when `work` settles rather than left to `once`. A
 * signal that aborts after the race was won would otherwise reject a promise
 * nobody is holding — an unhandled rejection, which is the WCR-02 tripwire and
 * a failing vitest gate, not a stray warning.
 */
function withinDeadline<T>(
  work: PromiseLike<T>,
  deadline: AbortSignal,
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    if (deadline.aborted) {
      reject(deadline.reason)
      return
    }
    const onAbort = () => reject(deadline.reason)
    deadline.addEventListener('abort', onAbort)
    work.then(
      (value) => {
        deadline.removeEventListener('abort', onAbort)
        resolve(value)
      },
      (error: unknown) => {
        deadline.removeEventListener('abort', onAbort)
        reject(error instanceof Error ? error : new Error(String(error)))
      },
    )
  })
}

/**
 * The platform's `fetch`, with the headers *and* the body raced against the
 * deadline in JS rather than left to the transport.
 *
 * Handing the deadline to `fetch` on the `Request` is not enough in WebKit, for
 * two reasons, each measured in Playwright's WebKit against a server that sends
 * headers and then stalls:
 *
 * - **The body is not aborted.** A request still waiting for headers fails
 *   when its signal fires, but a response whose headers arrived and whose body
 *   then stalled waits forever: 15 hangs in 15 reads. Chromium and Firefox
 *   abort the body in every case.
 * - **The signal chain can be garbage-collected.** The deadline reaches the
 *   `Request` through `AbortSignal.any`, and WebKit can collect a link in that
 *   chain, after which the deadline fires and nothing hears it. A listener on
 *   `request.signal` missed the abort 2 times in 10 under allocation pressure.
 *   A listener on the deadline itself, held strongly as it is here, missed it
 *   0 times in 10. So even a JS race is only reliable against `deadline`
 *   directly, and a request still waiting for headers is raced too.
 *
 * Together they were a room stuck on "Loading messages…" for 97 s on an
 * iPhone. Its timeline got headers in 640 ms and its 6.7 KB body 107 s later,
 * over a stalled HTTP/3 stream, while the server had answered in 6 ms.
 *
 * `request.signal` is still raced, but as the path for a *caller's* own abort
 * (the QR stores pass one), which reaches this function no other way. The
 * transport still receives the signal as well, so an engine that honors it
 * tears the connection down. What bounds the wait is the race.
 *
 * A body abandoned by the race is cancelled, and so is one whose headers
 * arrive after the race was lost, so a stalled transfer does not hold its
 * connection. Over HTTP/1.1 six of those fill a browser's per-host pool.
 *
 * Reading the body here also fixes the wording of a failure mid-body.
 * openapi-fetch reads the body *outside* the try that runs `onError`, so such
 * a failure reached callers as the engine's raw message ("The user aborted a
 * request."). Read here, it is reworded exactly like one before headers.
 *
 * Buffering costs nothing a caller relies on. No `/v1` call streams its body
 * (none passes `parseAs: 'stream'`), and media is fetched by
 * `media/media-service.ts`, not this client.
 */
async function fetchWithinDeadline(
  fetch: Platform['fetch'],
  request: Request,
  flight: Flight | undefined,
): Promise<Response> {
  const deadline = flight?.deadline ?? null
  const trace = flight?.trace ?? null
  const bounded = <T>(work: PromiseLike<T>): Promise<T> => {
    const byCaller = withinDeadline(work, request.signal)
    return deadline === null ? byCaller : withinDeadline(byCaller, deadline)
  }
  const fail = (error: unknown): never => {
    trace?.end(
      outcomeOf(deadline, request.signal),
      failureKind(error),
      transportFailureOf(error)?.detail,
    )
    throw error
  }
  trace?.sent()
  const pending = fetch(request, undefined, flight?.deadlineMs)
  let response: Response
  try {
    response = await bounded(pending)
  } catch (error) {
    // Headers that turn up after the race was lost still open a body, and
    // nothing else will ever read or cancel it.
    pending.then(
      (late) => {
        trace?.late(transportVersion(late))
        late.body?.cancel().catch(() => {})
      },
      () => {},
    )
    return fail(error)
  }
  trace?.headers(response.status, transportVersion(response))
  if (response.body === null || NULL_BODY_STATUSES.has(response.status)) {
    trace?.end('ok')
    return response
  }
  const reader = response.body.getReader()
  let body: Uint8Array<ArrayBuffer>
  try {
    body = await bounded(readAll(reader))
  } catch (error) {
    // Settles the pending read as done, so `readAll` returns into a race that
    // is already decided rather than leaving anything unhandled.
    reader.cancel(error).catch(() => {})
    return fail(error)
  }
  trace?.end('ok')
  return rebuilt(response, body)
}

/**
 * What kind of failure ended a request, as one of a few fixed words.
 *
 * For the readout (`api:failed` in `perf.ts`), which may be kept on disk and
 * so cannot carry the message itself: `reqwest` quotes the request URL, and
 * the URL names an account and a room.
 *
 * The shell's own transport says why on the error's `cause`: `dns`,
 * `refused`, `connect_timeout`, `tls`, `reset`, `body`, `cancelled`, `scope`
 * or `other` (ADR 0127 § 4). That is used as it stands. Otherwise a
 * `TypeError` is a browser's `fetch` failure, which says no more than that.
 *
 * The return type is the allow-list (`FailureKind` in `perf.ts`), so the
 * compiler and not this comment is what keeps a message out of the readout.
 */
export function failureKind(error: unknown): FailureKind {
  const transport = transportFailureOf(error)
  if (transport !== null) {
    return transport.kind
  }
  return causeField(error, 'name') === 'TypeError' ? 'fetch' : 'other'
}

/**
 * `response` with its body swapped for bytes already read.
 *
 * The constructor takes only status, status text and headers, and would leave
 * `url` empty, `redirected` false and `type` `default` on every `/v1`
 * response. Nothing reads them today, but a caller that one day checked
 * `redirected` to spot a proxy, or `type` to diagnose CORS, would silently
 * read defaults. So they are copied across as own properties, the way
 * `platform/shell-http.ts` sets `url` on the responses it builds.
 */
function rebuilt(response: Response, body: Uint8Array<ArrayBuffer>): Response {
  const copy = new Response(body, {
    status: response.status,
    statusText: response.statusText,
    headers: response.headers,
  })
  Object.defineProperties(copy, {
    url: { value: response.url },
    redirected: { value: response.redirected },
    type: { value: response.type },
  })
  return copy
}

/** What `createApiClient` keeps per in-flight request. */
interface Flight {
  deadlineMs: number
  deadline: AbortSignal | null
  /** `null` while perf marks are off. */
  trace: RequestTrace | null
}

/**
 * Which of the two signals ended a request, for the readout. The deadline is
 * checked first because `request.signal` follows it: when the deadline fires,
 * `request.signal` reads aborted too, and checking it first would report
 * every timeout as the caller's own abort.
 */
function outcomeOf(
  deadline: AbortSignal | null,
  signal: AbortSignal,
): RequestOutcome {
  if (deadline?.aborted === true) {
    return 'timeout'
  }
  return signal.aborted ? 'aborted' : 'failed'
}

/** Statuses a `Response` may not be constructed with a body for. */
const NULL_BODY_STATUSES = new Set([101, 103, 204, 205, 304])

async function readAll(
  reader: ReadableStreamDefaultReader<Uint8Array>,
): Promise<Uint8Array<ArrayBuffer>> {
  const chunks: Uint8Array[] = []
  let length = 0
  for (;;) {
    const { done, value } = await reader.read()
    if (done) {
      break
    }
    chunks.push(value)
    length += value.byteLength
  }
  const body = new Uint8Array(length)
  let offset = 0
  for (const chunk of chunks) {
    body.set(chunk, offset)
    offset += chunk.byteLength
  }
  return body
}

/**
 * What the reader sees when a request never got an answer.
 *
 * "Fetch is aborted" is WebKit's words for our own deadline firing, and it
 * tells a reader nothing they can act on — it names a mechanism, blames
 * something that sounds like a bug, and does not mention the one thing that
 * would actually help. These say what happened and what to try, in the
 * vocabulary `matrix-oauth-qr.ts` already uses for the same situation.
 */
export const REQUEST_TIMEOUT_MESSAGE =
  'Axon did not respond in time. Check the connection and try again.'
export const REQUEST_UNREACHABLE_MESSAGE =
  'Could not reach Axon. Check the connection and try again.'

/**
 * A request that never produced a response, reworded for a reader.
 *
 * Both abort names are the deadline. Per spec `AbortSignal.timeout` aborts
 * with a `TimeoutError`, and `AbortSignal.any` forwards that reason — but
 * WebKit rejects the fetch with its own generic `AbortError` ("Fetch is
 * aborted") instead, which is what an iPhone actually reports. Keying on
 * either is what makes this work on the engine the reports come from.
 *
 * Treating an abort as a deadline is sound here because this client aborts
 * for exactly one reason. The QR stores pass a signal of their own, but they
 * decide what happened from `controller.signal.aborted` rather than from the
 * message, so their classification is unaffected by this rewording.
 *
 * A `TypeError` is how `fetch` reports a transport failure — DNS, refused,
 * connection cut mid-flight. Anything else keeps its own message: a real bug
 * should not be dressed up as a network blip.
 */
export function requestFailureMessage(cause: unknown): string {
  switch (causeField(cause, 'name')) {
    case 'TimeoutError':
    case 'AbortError':
      return REQUEST_TIMEOUT_MESSAGE
    case 'TypeError':
      return REQUEST_UNREACHABLE_MESSAGE
    default:
      return causeField(cause, 'message') ?? REQUEST_UNREACHABLE_MESSAGE
  }
}

/**
 * Read a string field off a thrown value, whatever it is.
 *
 * Structural rather than `instanceof Error`, because **an abort is not
 * necessarily an `Error`**. A fetch aborts with a `DOMException`, and while
 * `DOMException` inherits from `Error` in a browser, it does not under jsdom —
 * `new DOMException(…) instanceof Error` is `false` there. An `instanceof`
 * guard therefore passes its unit tests on the exact input it is meant to
 * classify and then takes the wrong branch, or the reverse. Reading the field
 * is true in both.
 */
export function causeField(
  cause: unknown,
  field: 'name' | 'message',
): string | null {
  if (typeof cause !== 'object' || cause === null || !(field in cause)) {
    return null
  }
  const value = (cause as Record<string, unknown>)[field]
  return typeof value === 'string' && value !== '' ? value : null
}

/**
 * Whether a `getToken()` result is something that has to be waited on.
 *
 * Duck-typed rather than `instanceof Promise`, which is the narrower and more
 * dangerous test: a polyfilled promise, or a genuine one built in another
 * realm, is not an `instanceof` match. Either would fall to the unraced branch
 * and be awaited with no deadline at all — reproducing the unbounded hang this
 * whole seam exists to prevent, on a code path that reads identically to the
 * protected one. No `AuthProvider` here returns such a value today, but the
 * interface is a seam that third-party providers are meant to fit, and a
 * thenable is exactly what a hand-rolled one is most likely to hand back.
 *
 * The synchronous case still bypasses the race: a string has no `then`, so a
 * pasted token costs no extra microtask (which is load-bearing — see the
 * comment at the call site).
 */
function isThenable(value: unknown): value is PromiseLike<string | null> {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as PromiseLike<unknown>).then === 'function'
  )
}

/**
 * The rejection a caller sees for a request that never got a response.
 *
 * `name` and `cause` are carried over from the original so anything that
 * classifies by them still can — only the human-facing `message` changes.
 */
export class RequestFailedError extends Error {
  constructor(cause: unknown) {
    super(requestFailureMessage(cause), { cause })
    this.name = causeField(cause, 'name') ?? 'RequestFailedError'
  }
}

/**
 * Build the API client over the auth seam (ADR 0046, M-W2).
 *
 * Two middleware concerns, matching the server's bearer scheme (ADR 0029):
 * attach `Authorization: Bearer <token>` when the provider has a token, and
 * report any 401 back to the provider — the response still flows to the
 * caller, so call sites see the error envelope while the provider handles the
 * session consequence (e.g. dropping a revoked token).
 *
 * `baseUrl` defaults to same-origin (`/`), which is the Vite dev-proxy setup;
 * a separately-hosted browser deployment passes the server origin and relies
 * on the server's CORS allow-list (M-W1.5, still unbuilt).
 *
 * `platform` is the transport seam (ADR 0102 § 2). A packaged build passes one
 * whose `fetch` runs in the shell process, which is why it is never a CORS
 * client; the browser gets its own `fetch` and behaves exactly as before.
 *
 * `timeoutMs` is the deadline every request gets (see
 * [`API_REQUEST_TIMEOUT_MS`]); tests shorten it, and `0` disables every
 * deadline. `routeTimeouts` replaces it for the routes it names (see
 * [`AXON_DEADLINES_MS`]); tests shorten those too.
 */
export function createApiClient(
  auth: AuthProvider,
  baseUrl = '/',
  platform: Pick<Platform, 'fetch'> = browserPlatform(),
  timeoutMs = API_REQUEST_TIMEOUT_MS,
  routeTimeouts: RouteDeadlines = AXON_DEADLINES_MS,
  previewSendMs = AXON_PREVIEW_SEND_MS,
): ApiClient {
  // Each outgoing request's deadline, held strongly for as long as its request
  // is in flight. `fetchWithinDeadline` must race the deadline itself, not the
  // `Request` signal derived from it, which WebKit can let go of (see there).
  // The request's perf trace rides along, because it starts here, before the
  // token wait, and ends there.
  const flights = new WeakMap<Request, Flight>()
  const client = createClient<paths>({
    baseUrl,
    fetch: (request) =>
      fetchWithinDeadline(platform.fetch, request, flights.get(request)),
  })

  const bearer: Middleware = {
    async onRequest({ request, schemaPath }) {
      let ms = deadlineMs(request.method, schemaPath, timeoutMs, routeTimeouts)
      if (
        PREVIEW_ROUTES.has(`${request.method.toUpperCase()} ${schemaPath}`) &&
        (await carriesPreviews(request))
      )
        ms = Math.max(ms, previewSendMs)
      // Created before the token is asked for, because acquiring one can be a
      // network round trip of its own — see `withinDeadline`.
      const deadline = timeoutMs > 0 ? AbortSignal.timeout(ms) : null
      const trace = perfTraceRequest(request.url)
      // Only a provider that *went* somewhere can fail to come back, and the
      // synchronous ones are the common case (a pasted token is a string).
      // Racing those would add microtask hops to every request in the client
      // for a hang that cannot happen — and the ordering shift is observable,
      // not merely wasteful: it moves when the request leaves relative to the
      // render that a caller may already have painted from the optimistic echo
      // beside it.
      const pending = auth.getToken()
      let token: string | null
      try {
        token =
          deadline === null || !isThenable(pending)
            ? await pending
            : await withinDeadline(pending, deadline)
        if (token !== null) {
          request.headers.set('authorization', `Bearer ${token}`)
        }
        // Last, so the rebuilt request carries the header just set on it.
        const signed = withDeadline(request, deadline)
        flights.set(signed, { deadline, deadlineMs: ms, trace })
        return signed
      } catch (error) {
        // Everything between the trace starting and the request reaching
        // `fetchWithinDeadline` is inside this `try`, not only the token
        // wait. A token that is not a legal header value makes `headers.set`
        // throw, and a trace that never ends would leave the readout's
        // `inflight` one too high for the rest of the session.
        trace?.end(outcomeOf(deadline, request.signal), failureKind(error))
        throw error
      }
    },
    onResponse({ response }) {
      if (response.status === 401) {
        auth.onAuthFailure()
      }
      return response
    },
    // One place to reword every request that never got an answer. Doing it
    // here rather than at each `catch` is what makes the wording uniform:
    // roughly twenty stores stringify a caught error straight into a signal
    // the UI renders, and each one would otherwise have to remember.
    onError({ error }) {
      return error instanceof RequestFailedError
        ? error
        : new RequestFailedError(error)
    },
  }
  client.use(bearer)
  return client
}

/**
 * The rejection policy for fire-and-forget API work (AGENTS.md guardrail;
 * WCR-02). openapi-fetch returns HTTP errors in the `{ error }` envelope, but
 * a *network-level* failure — server unreachable, connection dropped
 * mid-flight — **rejects**. A background task nobody awaits must catch that
 * rejection or it surfaces as an unhandled promise rejection (and fails the
 * vitest gate). Failures are swallowed by design: every call site has a
 * rendered fallback (a stub row, a stale cache, a retry on the next trigger),
 * so the only wrong outcome is the uncaught rejection itself. Work whose
 * failure needs UI (an error signal, a re-queue) handles rejection itself
 * instead of using this.
 */
export function inBackground(task: Promise<unknown>): void {
  void task.catch(() => {})
}

/**
 * Whether an HTTP error status is worth retrying unchanged. A 5xx or a 429 says
 * nothing about the request itself (axon, or the homeserver behind it, was
 * slow, down or busy); any other 4xx is a verdict, and resending the same
 * request would only earn it again — including a 401 after sign-out.
 *
 * A request that never got an answer rejects instead of resolving, so callers
 * treat a rejection as transient on their own.
 */
export function isTransientStatus(status: number): boolean {
  return status >= 500 || status === 429
}

/** Whether an openapi-fetch `error` value is the server's error envelope. */
export function isErrorEnvelope(error: unknown): error is ErrorEnvelope {
  if (typeof error !== 'object' || error === null || !('error' in error)) {
    return false
  }
  const body = (error as { error: unknown }).error
  return (
    typeof body === 'object' &&
    body !== null &&
    typeof (body as { code?: unknown }).code === 'string' &&
    typeof (body as { message?: unknown }).message === 'string'
  )
}

/** The envelope's machine-readable code, or `null` for non-envelope errors. */
export function apiErrorCode(error: unknown): string | null {
  return isErrorEnvelope(error) ? error.error.code : null
}

/**
 * A human-readable message for any openapi-fetch `error` value — the
 * envelope's message when the server sent one, a generic fallback when the
 * body was something else (a proxy error page, an empty body, …).
 */
export function apiErrorMessage(error: unknown): string {
  return isErrorEnvelope(error)
    ? error.error.message
    : 'unexpected server response'
}

/**
 * Whether a failed request is the server's answer for a route it does not
 * have: Axon's `/v1` fallback, which is the only `404` that says "route not
 * found". A room or account that is not found answers differently, so this
 * tells "update the server" apart from "no such room".
 */
export function isMissingRoute(status: number, error: unknown): boolean {
  return status === 404 && apiErrorMessage(error) === 'route not found'
}
