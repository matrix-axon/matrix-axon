import { HttpResponse, delay, http } from 'msw'
import { setupServer } from 'msw/node'
import {
  afterAll,
  afterEach,
  beforeAll,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import type { AuthProvider } from '../auth/provider'
import { setPerfEnabled, setTelemetrySink } from '../perf'
import { recordTransportVersion } from '../platform/transport-report'
import {
  API_REQUEST_TIMEOUT_MS,
  apiErrorCode,
  apiErrorMessage,
  AXON_DEADLINES_MS,
  AXON_PREVIEW_SEND_MS,
  createApiClient,
  isErrorEnvelope,
  REQUEST_TIMEOUT_MESSAGE,
  REQUEST_UNREACHABLE_MESSAGE,
  requestFailureMessage,
} from './client'

const BASE_URL = 'http://axon.test'

const ACCOUNT = {
  account_id: '6b53f7f0-0000-4000-8000-000000000001',
  user_id: '@alice:example.org',
  homeserver_url: 'https://matrix.example.org',
  state: 'active',
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

function stubAuth(
  token: string | null | Promise<string | null>,
): AuthProvider & {
  failures: number
} {
  const auth = {
    failures: 0,
    getToken: () => token,
    onAuthFailure() {
      auth.failures += 1
    },
    LoginBootstrap: () => null,
  }
  return auth
}

describe('createApiClient', () => {
  it('attaches the bearer token and round-trips GET /v1/accounts', async () => {
    let seenAuthorization: string | null = null
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, ({ request }) => {
        seenAuthorization = request.headers.get('authorization')
        return HttpResponse.json({ data: [ACCOUNT] })
      }),
    )

    const api = createApiClient(stubAuth('tok-123'), BASE_URL)
    const { data, error, response } = await api.GET('/v1/accounts')

    expect(seenAuthorization).toBe('Bearer tok-123')
    expect(response.status).toBe(200)
    expect(error).toBeUndefined()
    expect(data?.data).toEqual([ACCOUNT])
  })

  it('awaits an async token provider (the OAuth-shaped seam)', async () => {
    let seenAuthorization: string | null = null
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, ({ request }) => {
        seenAuthorization = request.headers.get('authorization')
        return HttpResponse.json({ data: [] })
      }),
    )

    const api = createApiClient(
      stubAuth(Promise.resolve('tok-async')),
      BASE_URL,
    )
    await api.GET('/v1/accounts')

    expect(seenAuthorization).toBe('Bearer tok-async')
  })

  it('sends no Authorization header when signed out', async () => {
    let seenAuthorization: string | null = 'unset'
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, ({ request }) => {
        seenAuthorization = request.headers.get('authorization')
        return HttpResponse.json({ data: [] })
      }),
    )

    await createApiClient(stubAuth(null), BASE_URL).GET('/v1/accounts')

    expect(seenAuthorization).toBeNull()
  })

  it('reports a 401 to the provider and surfaces the error envelope', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json(
          {
            error: {
              code: 'unauthorized',
              message: 'invalid or revoked token',
            },
          },
          {
            status: 401,
            headers: { 'www-authenticate': 'Bearer error="invalid_token"' },
          },
        ),
      ),
    )

    const auth = stubAuth('revoked-token')
    const api = createApiClient(auth, BASE_URL)
    const { data, error, response } = await api.GET('/v1/accounts')

    expect(auth.failures).toBe(1)
    expect(response.status).toBe(401)
    expect(data).toBeUndefined()
    expect(apiErrorCode(error)).toBe('unauthorized')
    expect(apiErrorMessage(error)).toBe('invalid or revoked token')
  })

  it('does not report non-401 errors to the provider', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json(
          { error: { code: 'internal', message: 'boom' } },
          { status: 500 },
        ),
      ),
    )

    const auth = stubAuth('tok-123')
    const { error } = await createApiClient(auth, BASE_URL).GET('/v1/accounts')

    expect(auth.failures).toBe(0)
    expect(apiErrorCode(error)).toBe('internal')
  })

  it('parameterizes path templates', async () => {
    const accountId = ACCOUNT.account_id
    server.use(
      http.get(`${BASE_URL}/v1/accounts/${accountId}`, () =>
        HttpResponse.json({ data: ACCOUNT }),
      ),
    )

    const api = createApiClient(stubAuth('tok-123'), BASE_URL)
    const { data } = await api.GET('/v1/accounts/{account_id}', {
      params: { path: { account_id: accountId } },
    })

    expect(data?.data.user_id).toBe('@alice:example.org')
  })
})

describe('error envelope helpers', () => {
  it('recognizes the server envelope and rejects other shapes', () => {
    const envelope = {
      error: { code: 'not_found', message: 'route not found' },
    }
    expect(isErrorEnvelope(envelope)).toBe(true)
    for (const other of [
      null,
      undefined,
      'oops',
      {},
      { error: 'oops' },
      { error: {} },
    ]) {
      expect(isErrorEnvelope(other)).toBe(false)
    }
  })

  it('falls back for non-envelope errors', () => {
    expect(apiErrorCode(undefined)).toBeNull()
    expect(apiErrorMessage('<html>proxy error</html>')).toBe(
      'unexpected server response',
    )
  })
})

describe('the transport seam (ADR 0102 § 2)', () => {
  /**
   * `createApiClient` defaults to `browserPlatform()`, so a change that stopped
   * threading the injected platform through would leave every other test in
   * this file green — msw intercepts the global `fetch` either way. These
   * assert the injected function is the one that runs.
   */
  it('issues requests through the injected fetch, not the global', async () => {
    const calls: string[] = []
    const injected: typeof globalThis.fetch = async (input) => {
      calls.push(String(input instanceof Request ? input.url : input))
      return new Response(JSON.stringify({ data: [ACCOUNT] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }

    const api = createApiClient(stubAuth('tok-1'), BASE_URL, {
      fetch: injected,
    })
    const { data } = await api.GET('/v1/accounts')

    // No msw handler is registered, and the server is set to error on any
    // unhandled request — so a global-fetch fallback would fail this outright.
    expect(calls).toHaveLength(1)
    expect(calls[0]).toContain('/v1/accounts')
    expect(data?.data?.[0]?.account_id).toBe(ACCOUNT.account_id)
  })

  it('still carries the bearer token when the platform is injected', async () => {
    let seen: string | null = null
    const injected: typeof globalThis.fetch = async (input, init) => {
      const headers = new Headers(
        input instanceof Request ? input.headers : init?.headers,
      )
      seen = headers.get('authorization')
      return new Response(JSON.stringify({ data: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }

    const api = createApiClient(stubAuth('tok-2'), BASE_URL, {
      fetch: injected,
    })
    await api.GET('/v1/accounts')

    expect(seen).toBe('Bearer tok-2')
  })

  /**
   * The iPhone report behind this: a request issued across a WiFi→cell
   * handover never settles, because the connection it went out on no longer
   * has a route and nothing ever tears it down. Every caller copes with a
   * *rejected* request; none copes with one that never answers, so the room
   * list and the timeline sit on their placeholders until the app is
   * relaunched.
   */
  it('rejects a request that never answers, instead of hanging forever', async () => {
    server.use(http.get(`${BASE_URL}/v1/accounts`, () => new Promise(() => {})))

    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 40)

    await expect(api.GET('/v1/accounts')).rejects.toThrow()
  })

  it('leaves a request that answers in time alone', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [ACCOUNT] }),
      ),
    )

    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 5_000)
    const { data, error } = await api.GET('/v1/accounts')

    expect(error).toBeUndefined()
    expect(data?.data).toEqual([ACCOUNT])
  })

  /**
   * The QR stores pass their own 15 s signal per call and read
   * `controller.signal.aborted` to tell their timeout apart from a transport
   * failure. Replacing their signal rather than combining with it would make
   * every one of those calls unabortable.
   */
  it("keeps the caller's own abort working", async () => {
    server.use(http.get(`${BASE_URL}/v1/accounts`, () => new Promise(() => {})))

    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 5_000)
    const controller = new AbortController()
    const pending = api.GET('/v1/accounts', { signal: controller.signal })
    controller.abort()

    await expect(pending).rejects.toThrow()
    expect(controller.signal.aborted).toBe(true)
  })

  it('still sends the bearer token on a request it re-signed', async () => {
    let seenAuthorization: string | null = null
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, ({ request }) => {
        seenAuthorization = request.headers.get('authorization')
        return HttpResponse.json({ data: [ACCOUNT] })
      }),
    )

    const api = createApiClient(
      stubAuth('tok-deadline'),
      BASE_URL,
      undefined,
      5_000,
    )
    await api.GET('/v1/accounts')

    expect(seenAuthorization).toBe('Bearer tok-deadline')
  })

  /**
   * The deadline is attached by rebuilding the request, because
   * `Request.signal` is read-only. A rebuild that dropped the body would break
   * every mutation in the client while leaving reads working — so the body is
   * what this asserts, not the signal.
   */
  it('carries a request body through the re-signed request', async () => {
    let seenBody: unknown = null
    server.use(
      http.post(`${BASE_URL}/v1/accounts/login`, async ({ request }) => {
        seenBody = await request.json()
        return HttpResponse.json({ data: ACCOUNT }, { status: 201 })
      }),
    )

    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 5_000)
    await api.POST('/v1/accounts/login', {
      body: {
        username: '@alice:example.org',
        password: 'hunter2',
        homeserver_url: 'https://matrix.example.org',
      },
    })

    expect(seenBody).toMatchObject({ username: '@alice:example.org' })
  })

  /**
   * The hole the first version of this deadline had. `auth.getToken()` can go
   * to the network itself — the OAuth provider refreshes a near-expiry access
   * token by POSTing the token endpoint — so a deadline attached to the
   * outgoing request *after* awaiting the token never gets a chance to fire:
   * the middleware never returns, `fetch` is never called, and the request
   * hangs indefinitely while looking, in the bundle, exactly like a request
   * that has a deadline.
   */
  it('gives up when the token itself never arrives', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [ACCOUNT] }),
      ),
    )
    const hangingAuth: AuthProvider = {
      getToken: () => new Promise<string | null>(() => {}),
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    }

    const api = createApiClient(hangingAuth, BASE_URL, undefined, 40)

    await expect(api.GET('/v1/accounts')).rejects.toThrow()
  })

  /**
   * The WebKit hole, reproduced here by a transport that does what WebKit
   * does. Its headers arrive, part of the body follows, and the rest never
   * does. The stream also never listens to the abort, as WebKit's body does
   * not when the signal came on a `Request`. Chromium's and Node's `fetch`
   * abort a stalled body themselves, so a test that used msw here would pass
   * without the fix; the stalling transport is the whole point.
   */
  it('fails a body that stalls after its headers, even when the transport ignores the abort', async () => {
    let cancelled = false
    const stalling: typeof globalThis.fetch = async () => {
      const body = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode('{"data":['))
        },
        cancel() {
          cancelled = true
        },
      })
      return new Response(body, {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }

    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: stalling },
      40,
    )

    await expect(api.GET('/v1/accounts')).rejects.toThrow(
      REQUEST_TIMEOUT_MESSAGE,
    )
    // Released, not merely abandoned: a stalled transfer left to itself keeps
    // its connection, and six of them fill a browser's per-host pool.
    expect(cancelled).toBe(true)
  })

  it("stops a stalled body on the caller's own abort too", async () => {
    let arrived!: () => void
    const headersIn = new Promise<void>((resolve) => (arrived = resolve))
    const stalling: typeof globalThis.fetch = async () => {
      arrived()
      return new Response(new ReadableStream<Uint8Array>(), { status: 200 })
    }

    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: stalling },
      5_000,
    )
    const controller = new AbortController()
    const pending = api.GET('/v1/accounts', { signal: controller.signal })
    await headersIn
    controller.abort()

    await expect(pending).rejects.toThrow()
  })

  /**
   * The rebuilt response must still say where it came from. A caller checking
   * `redirected` to spot a proxy, or `type` to diagnose CORS, would otherwise
   * read constructor defaults on every `/v1` response (review on #487).
   */
  it('keeps url, redirected and type on the rebuilt response', async () => {
    const injected: typeof globalThis.fetch = async () => {
      const response = new Response('{"data":[]}', {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
      // A plain `Response` cannot carry these, so the fixture sets them the
      // way a real network response would have them.
      Object.defineProperties(response, {
        url: { value: `${BASE_URL}/v1/accounts/after-redirect` },
        redirected: { value: true },
        type: { value: 'cors' },
      })
      return response
    }
    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: injected },
      5_000,
    )

    const { response } = await api.GET('/v1/accounts')

    expect(response.url).toBe(`${BASE_URL}/v1/accounts/after-redirect`)
    expect(response.redirected).toBe(true)
    expect(response.type).toBe('cors')
  })

  /**
   * Reading the body means rebuilding the `Response`, and the constructor
   * throws on a body for these statuses, so a 204 must come through untouched.
   * The rebuild must also carry everything openapi-fetch reads.
   */
  it('passes a bodiless response through and keeps status and headers on the rest', async () => {
    const statuses = [204, 409]
    const injected: typeof globalThis.fetch = async () => {
      const status = statuses.shift()
      return status === 204
        ? new Response(null, { status })
        : new Response(
            JSON.stringify({ error: { code: 'conflict', message: 'no' } }),
            {
              status,
              statusText: 'Conflict',
              headers: { 'content-type': 'application/json', 'x-seen': '1' },
            },
          )
    }
    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: injected },
      5_000,
    )

    const empty = await api.GET('/v1/accounts')
    expect(empty.response.status).toBe(204)
    expect(empty.error).toBeUndefined()

    const refused = await api.GET('/v1/accounts')
    expect(refused.response.status).toBe(409)
    expect(refused.response.statusText).toBe('Conflict')
    expect(refused.response.headers.get('x-seen')).toBe('1')
    expect(apiErrorCode(refused.error)).toBe('conflict')
  })

  it('does not leave a rejection behind when the token wins the race', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [ACCOUNT] }),
      ),
    )
    const unhandled = vi.fn()
    process.on('unhandledRejection', unhandled)
    try {
      // Deadline shorter than the wait that follows, so it fires well after
      // the token resolved and the race was already decided.
      const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 20)
      await api.GET('/v1/accounts')
      await new Promise((resolve) => setTimeout(resolve, 80))
    } finally {
      process.off('unhandledRejection', unhandled)
    }

    expect(unhandled).not.toHaveBeenCalled()
  })
})

/**
 * The client is what feeds `perfTraceRequest`, and its tests in `perf.test.ts`
 * drive a trace by hand. These prove the client calls it at the right points,
 * so a readout line means what it says about a real request.
 */
describe('request telemetry', () => {
  const marks: { name: string; detail: Record<string, unknown> }[] = []
  beforeAll(() => {
    setPerfEnabled(true)
    setTelemetrySink((name, _at, detail) => {
      marks.push({ name, detail: detail ?? {} })
    })
  })
  afterEach(() => {
    marks.length = 0
    // Off and on again empties `api:failed`'s rate-limit window, which would
    // otherwise carry one test's failures into the next.
    setPerfEnabled(false)
    setPerfEnabled(true)
  })
  afterAll(() => {
    setTelemetrySink(null)
    setPerfEnabled(false)
  })

  const deadlines = () => marks.filter((mark) => mark.name === 'api:deadline')

  it('reports a deadline that fired mid-body, with when the headers came', async () => {
    const stalling: typeof globalThis.fetch = async () =>
      new Response(new ReadableStream<Uint8Array>(), { status: 200 })
    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: stalling },
      40,
    )

    await expect(api.GET('/v1/accounts')).rejects.toThrow()

    expect(deadlines()).toHaveLength(1)
    expect(deadlines()[0].detail).toMatchObject({
      route: 'accounts',
      stage: 'body',
    })
    expect(deadlines()[0].detail.hdr).toEqual(expect.any(Number))
  })

  it('reports a deadline that fired before the request was even sent', async () => {
    const hangingAuth: AuthProvider = {
      getToken: () => new Promise<string | null>(() => {}),
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    }
    const api = createApiClient(hangingAuth, BASE_URL, undefined, 40)

    await expect(api.GET('/v1/accounts')).rejects.toThrow()

    expect(deadlines().map((mark) => mark.detail.stage)).toEqual(['token'])
  })

  /**
   * A transport that ignores the abort and answers anyway is the WebKit
   * behavior the client races around. It is only visible if it is reported.
   */
  it('reports headers that arrive after the deadline gave up on them', async () => {
    let answer!: (response: Response) => void
    const ignoring: typeof globalThis.fetch = () =>
      new Promise<Response>((resolve) => (answer = resolve))
    const api = createApiClient(
      stubAuth('tok-123'),
      BASE_URL,
      { fetch: ignoring },
      40,
    )

    await expect(api.GET('/v1/accounts')).rejects.toThrow()
    expect(deadlines().map((mark) => mark.detail.stage)).toEqual(['headers'])

    answer(new Response('{"data":[]}', { status: 200 }))
    await vi.waitFor(() =>
      expect(marks.map((mark) => mark.name)).toContain('api:late'),
    )
  })

  /**
   * The shell's own transport says why on the error's cause (ADR 0127 § 4):
   * that word, and its closed-set detail, are what the readout records.
   */
  it("reports the shell transport's own category and detail", async () => {
    const refusing: typeof globalThis.fetch = () =>
      Promise.reject(
        new TypeError("the shell's transport failed (refused)", {
          cause: { kind: 'refused', detail: 'ConnectionRefused' },
        }),
      )
    const api = createApiClient(stubAuth('tok-123'), BASE_URL, {
      fetch: refusing,
    })

    await expect(api.GET('/v1/accounts')).rejects.toThrow(
      REQUEST_UNREACHABLE_MESSAGE,
    )
    expect(
      marks.find((mark) => mark.name === 'api:failed')?.detail,
    ).toMatchObject({
      kind: 'refused',
      detail: 'ConnectionRefused',
      stage: 'headers',
      ver: null,
    })
  })

  it('records the version a body failure arrived over', async () => {
    const truncating: typeof globalThis.fetch = async () => {
      const response = new Response(
        new ReadableStream<Uint8Array>({
          pull(controller) {
            controller.error(
              new TypeError("the shell's transport failed (reset)", {
                cause: { kind: 'reset', detail: 'ConnectionReset' },
              }),
            )
          },
        }),
        { status: 200 },
      )
      recordTransportVersion(response, 'h2')
      return response
    }
    const api = createApiClient(stubAuth('tok-123'), BASE_URL, {
      fetch: truncating,
    })

    await expect(api.GET('/v1/accounts')).rejects.toThrow(
      REQUEST_UNREACHABLE_MESSAGE,
    )
    expect(
      marks.find((mark) => mark.name === 'api:failed')?.detail,
    ).toMatchObject({
      kind: 'reset',
      detail: 'ConnectionReset',
      stage: 'body',
      ver: 'h2',
    })
  })

  /**
   * A trace that never ends leaves `inflight` one too high for good. The
   * token wait was covered; setting the header was not, and it throws on a
   * token that is not a legal header value.
   */
  it('ends the trace when the request cannot even be signed', async () => {
    const unsignable = createApiClient(stubAuth('bad\ntoken'), BASE_URL)
    await expect(unsignable.GET('/v1/accounts')).rejects.toThrow()

    const failing: typeof globalThis.fetch = () =>
      Promise.reject(new TypeError('Load failed'))
    const api = createApiClient(stubAuth('tok-123'), BASE_URL, {
      fetch: failing,
    })
    await expect(api.GET('/v1/accounts')).rejects.toThrow()

    const failed = marks.filter((mark) => mark.name === 'api:failed')
    expect(failed.map((mark) => mark.detail.inflight)).toEqual([1, 1])
    expect(failed.map((mark) => mark.detail.stage)).toEqual([
      'token',
      'headers',
    ])
  })

  it("does not call a caller's own abort a deadline", async () => {
    server.use(http.get(`${BASE_URL}/v1/accounts`, () => new Promise(() => {})))
    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 5_000)
    const controller = new AbortController()
    const pending = api.GET('/v1/accounts', { signal: controller.signal })
    controller.abort()

    await expect(pending).rejects.toThrow()
    expect(deadlines()).toEqual([])
  })
})

describe("deadlines that wait past axon's own (issues 872 and 879)", () => {
  const ACCT = ACCOUNT.account_id
  const ROOM = '!room:example.org'
  const ROOMS = `${BASE_URL}/v1/accounts/${ACCT}/rooms`
  const READ = `${ROOMS}/${encodeURIComponent(ROOM)}/read`
  const TYPING = `${ROOMS}/${encodeURIComponent(ROOM)}/typing`
  const AVATAR = `${ROOMS}/${encodeURIComponent(ROOM)}/avatar`

  /**
   * Each entry is axon's default timeout for the route plus five seconds. A
   * value at or under the floor would be pointless, and one under axon's
   * timeout would bring back the bug: the client hangs up, axon drops the
   * call, and neither the user nor the homeserver gate hears axon's 504.
   */
  it("gives each loosely bounded route axon's default plus a margin", () => {
    expect(AXON_DEADLINES_MS).toEqual({
      'POST /v1/accounts/{account_id}/encryption/recovery': 480_000,
      'GET /v1/accounts/{account_id}/backup/coverage': 140_000,
      'POST /v1/accounts/{account_id}/backup/import': 380_000,
      'GET /v1/accounts/{account_id}/exclude_insecure_devices/impact': 35_000,
      'PUT /v1/accounts/{account_id}/exclude_insecure_devices': 115_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/send': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/send-status/{txn_id}': 70_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/send-sticker': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/polls': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/votes': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/polls/{event_id}/end': 35_000,
      'PUT /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}': 35_000,
      'DELETE /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}/reactions': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/read': 35_000,
      'POST /v1/rooms/read': 35_000,
      'POST /v1/accounts/{account_id}/rooms': 35_000,
      'POST /v1/accounts/{account_id}/rooms/dm': 35_000,
      'POST /v1/accounts/{account_id}/rooms/join': 35_000,
      'POST /v1/accounts/{account_id}/rooms/knock': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/leave': 35_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/forget': 35_000,
      'GET /v1/accounts/{account_id}/users/{user_id}/profile': 35_000,
      'GET /v1/accounts/{account_id}/directory/public_rooms': 35_000,
      'POST /v1/accounts/{account_id}/verify': 65_000,
      'POST /v1/accounts/{account_id}/rooms/{room_id}/send-media': 115_000,
      'PUT /v1/accounts/{account_id}/rooms/{room_id}/avatar': 65_000,
      'PUT /v1/accounts/{account_id}/profile/avatar': 65_000,
      'POST /v1/accounts/{account_id}/link-previews/generate': 30_000,
      'GET /v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}': 25_000,
    })
    for (const ms of Object.values(AXON_DEADLINES_MS)) {
      expect(ms).toBeGreaterThan(API_REQUEST_TIMEOUT_MS)
    }
  })

  it('forwards the recovery deadline to the transport', async () => {
    const fetch = vi.fn(async () =>
      Response.json({ data: { status: 'cancelled' } }),
    )
    const api = createApiClient(
      stubAuth('test-token'),
      'https://axon.example/axon',
      {
        fetch,
      },
    )
    await api.POST('/v1/accounts/{account_id}/encryption/recovery', {
      params: { path: { account_id: 'account' } },
      body: { action: 'cancel', flow_id: 'flow' },
    })
    expect(fetch).toHaveBeenCalledWith(expect.any(Request), undefined, 480_000)
  })

  it('lets a listed route outlive the floor', async () => {
    server.use(
      http.post(READ, async () => {
        await delay(150)
        return HttpResponse.json({ data: null })
      }),
    )
    const api = createApiClient(stubAuth('tok'), BASE_URL, undefined, 40, {
      'POST /v1/accounts/{account_id}/rooms/{room_id}/read': 5_000,
    })

    const { response } = await api.POST(
      '/v1/accounts/{account_id}/rooms/{room_id}/read',
      {
        params: { path: { account_id: ACCT, room_id: ROOM } },
        body: { event_id: '$e' },
      },
    )

    expect(response.status).toBe(200)
  })

  it("hands axon's 504 to the caller instead of its own timeout", async () => {
    server.use(
      http.post(READ, async () => {
        await delay(150)
        return HttpResponse.json(
          {
            error: {
              code: 'gateway_timeout',
              message: 'read receipt timed out after 30s',
            },
          },
          { status: 504 },
        )
      }),
    )
    const api = createApiClient(stubAuth('tok'), BASE_URL, undefined, 40, {
      'POST /v1/accounts/{account_id}/rooms/{room_id}/read': 5_000,
    })

    const { response, error } = await api.POST(
      '/v1/accounts/{account_id}/rooms/{room_id}/read',
      {
        params: { path: { account_id: ACCT, room_id: ROOM } },
        body: { event_id: '$e' },
      },
    )

    expect(response.status).toBe(504)
    expect(apiErrorCode(error)).toBe('gateway_timeout')
  })

  it('still bounds a listed route by its own deadline', async () => {
    server.use(http.post(READ, () => new Promise(() => {})))
    const api = createApiClient(stubAuth('tok'), BASE_URL, undefined, 5_000, {
      'POST /v1/accounts/{account_id}/rooms/{room_id}/read': 40,
    })

    await expect(
      api.POST('/v1/accounts/{account_id}/rooms/{room_id}/read', {
        params: { path: { account_id: ACCT, room_id: ROOM } },
        body: { event_id: '$e' },
      }),
    ).rejects.toThrow(REQUEST_TIMEOUT_MESSAGE)
  })

  // ADR 0132 § 6: axon runs a send carrying previews, even `[]`, under its
  // upload timeout, after a slot wait; an ordinary send keeps its own.
  it('gives a send that carries previews the preview-send deadline', async () => {
    expect(AXON_PREVIEW_SEND_MS).toBe(70_000)
    const SEND = `${ROOMS}/${encodeURIComponent(ROOM)}/send`
    server.use(
      http.post(SEND, async () => {
        await delay(150)
        return HttpResponse.json({ data: { event_id: '$sent' } })
      }),
    )
    const api = createApiClient(
      stubAuth('tok'),
      BASE_URL,
      undefined,
      40,
      { 'POST /v1/accounts/{account_id}/rooms/{room_id}/send': 40 },
      5_000,
    )
    const params = { path: { account_id: ACCT, room_id: ROOM } }

    const { response } = await api.POST(
      '/v1/accounts/{account_id}/rooms/{room_id}/send',
      { params, body: { body: 'https://example.org', url_previews: [] } },
    )
    expect(response.status).toBe(200)
    await expect(
      api.POST('/v1/accounts/{account_id}/rooms/{room_id}/send', {
        params,
        body: { body: 'plain', url_previews: null },
      }),
    ).rejects.toThrow(REQUEST_TIMEOUT_MESSAGE)
  })

  // ADR 0132 § 8: an edit that carries previews is bounded the same way.
  it('gives an edit that carries previews the preview-send deadline', async () => {
    const EDIT = `${ROOMS}/${encodeURIComponent(ROOM)}/events/:eventId`
    server.use(
      http.put(EDIT, async () => {
        await delay(150)
        return HttpResponse.json({ data: { event_id: '$edit' } })
      }),
    )
    const api = createApiClient(
      stubAuth('tok'),
      BASE_URL,
      undefined,
      40,
      {},
      5_000,
    )
    const params = { path: { account_id: ACCT, room_id: ROOM, event_id: '$e' } }
    const route = '/v1/accounts/{account_id}/rooms/{room_id}/events/{event_id}'

    const { response } = await api.PUT(route, {
      params,
      body: {
        body: 'https://example.org',
        url_previews: [{ matched_url: 'https://example.org', keep: true }],
      },
    })
    expect(response.status).toBe(200)
    await expect(
      api.PUT(route, { params, body: { body: 'plain' } }),
    ).rejects.toThrow(REQUEST_TIMEOUT_MESSAGE)
  })

  // Typing is bounded at 10 s by axon, so it keeps the floor.
  it('keeps the floor on a route the table does not list', async () => {
    server.use(
      http.put(TYPING, async () => {
        await delay(150)
        return HttpResponse.json({ data: null })
      }),
    )
    const api = createApiClient(stubAuth('tok'), BASE_URL, undefined, 40, {
      'POST /v1/accounts/{account_id}/rooms/{room_id}/read': 5_000,
    })

    await expect(
      api.PUT('/v1/accounts/{account_id}/rooms/{room_id}/typing', {
        params: { path: { account_id: ACCT, room_id: ROOM } },
        body: { typing: true },
      }),
    ).rejects.toThrow(REQUEST_TIMEOUT_MESSAGE)
  })

  // Setting a room avatar is an upload (60 s in axon); removing one is a
  // plain state write (15 s), which must not inherit the longer wait.
  it('matches the method as well as the path', async () => {
    const slowly = async () => {
      await delay(150)
      return HttpResponse.json({ data: null })
    }
    server.use(http.put(AVATAR, slowly), http.delete(AVATAR, slowly))
    const api = createApiClient(stubAuth('tok'), BASE_URL, undefined, 40, {
      'PUT /v1/accounts/{account_id}/rooms/{room_id}/avatar': 5_000,
    })
    const params = { path: { account_id: ACCT, room_id: ROOM } }

    await expect(
      api.DELETE('/v1/accounts/{account_id}/rooms/{room_id}/avatar', {
        params,
      }),
    ).rejects.toThrow(REQUEST_TIMEOUT_MESSAGE)
    const { response } = await api.PUT(
      '/v1/accounts/{account_id}/rooms/{room_id}/avatar',
      { params, body: { upload_id: 'up-1' } },
    )
    expect(response.status).toBe(200)
  })
})

describe('requestFailureMessage', () => {
  /**
   * What the reader used to be shown for our own 20 s deadline on an iPhone.
   * WebKit rejects with a generic `AbortError` rather than the spec's
   * `TimeoutError`, so both names have to land here or the engine the reports
   * come from is the one engine this does not cover.
   */
  it('rewords both abort names as a timeout', () => {
    for (const name of ['AbortError', 'TimeoutError']) {
      expect(
        requestFailureMessage(new DOMException('Fetch is aborted', name)),
      ).toBe(REQUEST_TIMEOUT_MESSAGE)
    }
  })

  /**
   * A `DOMException` is *not* `instanceof Error` under jsdom, though it is in
   * a browser. Classifying by that would pass on a hand-built `Error` and take
   * the wrong branch on the real thing — so the name is read structurally, and
   * this asserts the real type rather than a stand-in.
   */
  it('classifies a DOMException, which is not an Error here', () => {
    const abort = new DOMException('Fetch is aborted', 'AbortError')

    expect(abort instanceof Error).toBe(false)
    expect(requestFailureMessage(abort)).toBe(REQUEST_TIMEOUT_MESSAGE)
  })

  it("rewords fetch's transport failure as unreachable", () => {
    expect(requestFailureMessage(new TypeError('Load failed'))).toBe(
      REQUEST_UNREACHABLE_MESSAGE,
    )
  })

  it('leaves a real error its own message', () => {
    expect(requestFailureMessage(new Error('room is not encrypted'))).toBe(
      'room is not encrypted',
    )
  })

  it('has something to say about a thrown non-error', () => {
    expect(requestFailureMessage('nope')).toBe(REQUEST_UNREACHABLE_MESSAGE)
    expect(requestFailureMessage(undefined)).toBe(REQUEST_UNREACHABLE_MESSAGE)
  })

  it('reaches a caller through the client, not just in isolation', async () => {
    server.use(http.get(`${BASE_URL}/v1/accounts`, () => new Promise(() => {})))
    const api = createApiClient(stubAuth('tok-123'), BASE_URL, undefined, 40)

    await expect(api.GET('/v1/accounts')).rejects.toThrow(
      REQUEST_TIMEOUT_MESSAGE,
    )
  })

  /**
   * The `instanceof Promise` this used to gate on is not true of a thenable
   * from another realm or a polyfill, and such a value would have been awaited
   * with no deadline — the unbounded hang this seam exists to prevent, on a
   * path that reads exactly like the protected one.
   */
  it('races a thenable that is not a native Promise', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts`, () =>
        HttpResponse.json({ data: [ACCOUNT] }),
      ),
    )
    const thenableAuth: AuthProvider = {
      // A bare thenable: `instanceof Promise` is false, and it never settles.
      getToken: () => ({ then: () => {} }) as unknown as Promise<string | null>,
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    }

    const api = createApiClient(thenableAuth, BASE_URL, undefined, 40)

    await expect(api.GET('/v1/accounts')).rejects.toThrow()
  })
})
