import { signal } from '@preact/signals'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import {
  afterAll,
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from 'vitest'
import type { AuthProvider } from '../auth/provider'
import { browserPlatform } from '../platform'
import { withUploadWatchdog, type RawUpload } from '../platform/upload-watchdog'
import {
  createMediaService,
  MAX_UPLOAD_BYTES,
  uploadFailureMessage,
  uploadKind,
  type MediaFailure,
} from './media-service'

const BASE_URL = 'http://axon.test'
const ACCOUNT = '11111111-1111-4111-8111-111111111111'
// A truncated signature is deliberate in most of these fixtures — they only
// care about urls and refcounts — but `attempt` and the sniff need real ones.
const PNG = new Uint8Array([0x89, 0x50, 0x4e, 0x47])
const REAL_PNG = new Uint8Array([
  0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
])

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

function stubAuth(token: string | null = 'tok'): AuthProvider & {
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

/**
 * A platform whose uploads go through `raw`, in the production watchdog with
 * short bounds, so a test meets the bound that production has.
 */
function uploading(raw: RawUpload) {
  return {
    ...browserPlatform(),
    upload: withUploadWatchdog(raw, {
      stallMs: 40,
      responseMs: 40,
      checkMs: 5,
      resumeGraceMs: 0,
    }),
  }
}

/** Serve raw PNG bytes for every media path, counting how often it is hit. */
function serveBytes(): { fetches: number } {
  const state = { fetches: 0 }
  server.use(
    http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () => {
      state.fetches += 1
      return new HttpResponse(PNG, {
        headers: { 'content-type': 'image/png' },
      })
    }),
  )
  return state
}

let created: string[]
let revoked: string[]

beforeEach(() => {
  created = []
  revoked = []
  let n = 0
  vi.spyOn(URL, 'createObjectURL').mockImplementation(() => {
    const url = `blob:${n++}`
    created.push(url)
    return url
  })
  vi.spyOn(URL, 'revokeObjectURL').mockImplementation((url) => {
    revoked.push(String(url))
  })
})

afterEach(() => vi.restoreAllMocks())

describe('createMediaService.acquire', () => {
  it('resolves an mxc uri to an object url with a bearer token', async () => {
    let seenAuth: string | null = null
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        ({ request }) => {
          seenAuth = request.headers.get('authorization')
          return new HttpResponse(PNG, {
            headers: { 'content-type': 'image/png' },
          })
        },
      ),
    )
    const media = createMediaService({
      auth: stubAuth('tok-x'),
      baseUrl: BASE_URL,
    })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')

    expect(seenAuth).toBe('Bearer tok-x')
    expect(handle.result).toEqual({ ok: true, url: 'blob:0', format: null })
  })

  it('shares one fetch and one object url across concurrent acquires', async () => {
    const state = serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const [a, b] = await Promise.all([
      media.acquire(ACCOUNT, 'mxc://hs/dup'),
      media.acquire(ACCOUNT, 'mxc://hs/dup'),
    ])

    expect(state.fetches).toBe(1)
    expect(created).toHaveLength(1)
    expect(a.result).toEqual({ ok: true, url: 'blob:0', format: null })
    expect(b.result).toEqual({ ok: true, url: 'blob:0', format: null })
  })

  it('resolves a generated thumbnail through the thumbnail route', async () => {
    let seenUrl: string | null = null
    let seenAuth: string | null = null
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media/thumbnail`,
        ({ request }) => {
          seenUrl = request.url
          seenAuth = request.headers.get('authorization')
          return new HttpResponse(PNG, {
            headers: { 'content-type': 'image/png' },
          })
        },
      ),
    )
    const media = createMediaService({
      auth: stubAuth('tok-thumb'),
      baseUrl: BASE_URL,
    })

    const handle = await media.acquire(ACCOUNT, 'mxc://hs/full', {
      thumbnail: { width: 320, height: 320, method: 'scale' },
    })

    expect(handle.result).toEqual({ ok: true, url: 'blob:0', format: null })
    expect(seenAuth).toBe('Bearer tok-thumb')
    expect(seenUrl).toBe(
      `${BASE_URL}/v1/media/${ACCOUNT}/hs/full/thumbnail?width=320&height=320&method=scale`,
    )
  })

  it('caches generated thumbnails separately from the full media object', async () => {
    let fullFetches = 0
    let thumbnailFetches = 0
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () => {
        fullFetches += 1
        return new HttpResponse(PNG, {
          headers: { 'content-type': 'image/png' },
        })
      }),
      http.get(`${BASE_URL}/v1/media/:account/:server/:media/thumbnail`, () => {
        thumbnailFetches += 1
        return new HttpResponse(PNG, {
          headers: { 'content-type': 'image/png' },
        })
      }),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const full = await media.acquire(ACCOUNT, 'mxc://hs/same')
    const thumb = await media.acquire(ACCOUNT, 'mxc://hs/same', {
      thumbnail: { width: 320, height: 320 },
    })
    full.release()
    thumb.release()
    const thumbAgain = await media.acquire(ACCOUNT, 'mxc://hs/same', {
      thumbnail: { width: 320, height: 320 },
    })

    expect(fullFetches).toBe(1)
    expect(thumbnailFetches).toBe(1)
    expect(created).toEqual(['blob:0', 'blob:1'])
    expect(thumbAgain.result).toEqual({ ok: true, url: 'blob:1', format: null })
  })

  it('names the event a request is for, and caches it apart (ADR 0138 § 4)', async () => {
    const seen: string[] = []
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        ({ request }) => {
          seen.push(new URL(request.url).search)
          return new HttpResponse(PNG, {
            headers: { 'content-type': 'image/png' },
          })
        },
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const event = { roomId: '!room:hs', eventId: '$event' }

    const plain = await media.acquire(ACCOUNT, 'mxc://hs/scoped')
    const scoped = await media.acquire(ACCOUNT, 'mxc://hs/scoped', { event })
    const again = await media.acquire(ACCOUNT, 'mxc://hs/scoped', { event })

    expect(seen).toEqual(['', '?room_id=%21room%3Ahs&event_id=%24event'])
    expect(scoped.result).not.toEqual(plain.result)
    expect(again.result).toEqual(scoped.result)
  })

  it('keeps a released blob available below the cap', async () => {
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const handle = await media.acquire(ACCOUNT, 'mxc://hs/keep')
    handle.release()
    expect(revoked).toEqual([])

    // Re-acquiring hits the cache: no second fetch, no new object url.
    const again = await media.acquire(ACCOUNT, 'mxc://hs/keep')
    expect(again.result).toEqual({ ok: true, url: 'blob:0', format: null })
    expect(created).toHaveLength(1)
  })

  it('revokes the oldest zero-ref blob once the cap is exceeded', async () => {
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    // 33 distinct keys, each acquired then released → 33 zero-ref entries,
    // one past the cap of 32, so the oldest (blob:0) is revoked exactly once.
    for (let i = 0; i < 33; i++) {
      const handle = await media.acquire(ACCOUNT, `mxc://hs/m${i}`)
      handle.release()
    }

    expect(revoked).toEqual(['blob:0'])
  })

  it('never revokes an entry that still has holders, even past the cap', async () => {
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    // Hold one entry (refs stays 1, never zero-ref), then churn far past the
    // cap. The held blob must never be revoked — the core hazard.
    const held = await media.acquire(ACCOUNT, 'mxc://hs/held')
    expect(held.result).toEqual({ ok: true, url: 'blob:0', format: null })

    for (let i = 0; i < 40; i++) {
      const handle = await media.acquire(ACCOUNT, `mxc://hs/n${i}`)
      handle.release()
    }

    expect(revoked).not.toContain('blob:0')
    held.release()
  })

  it('maps a 401 to an auth failure and notifies the provider', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json({ error: {} }, { status: 401 }),
      ),
    )
    const auth = stubAuth()
    const media = createMediaService({ auth, baseUrl: BASE_URL })

    const handle = await media.acquire(ACCOUNT, 'mxc://hs/x')
    expect(handle.result).toEqual({
      ok: false,
      error: { kind: 'auth', status: 401 },
    })
    expect(auth.failures).toBe(1)
  })

  it('maps 404 and 413 to their failure kinds', async () => {
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json({ error: {} }, { status: 404 }),
      ),
    )
    expect((await media.acquire(ACCOUNT, 'mxc://hs/a')).result).toEqual({
      ok: false,
      error: { kind: 'not_found', status: 404 },
    })

    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json({ error: {} }, { status: 413 }),
      ),
    )
    expect((await media.acquire(ACCOUNT, 'mxc://hs/b')).result).toEqual({
      ok: false,
      error: { kind: 'too_large', status: 413 },
    })
  })

  it('returns a network failure for a malformed mxc uri without fetching', async () => {
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'not-an-mxc')
    expect(handle.result).toEqual({ ok: false, error: { kind: 'network' } })
  })

  it('refetches after invalidate instead of returning the cached url', async () => {
    // The retry behind issue #359 exists to hand the `<img>` bytes it has not
    // already failed on. A component-local generation cannot do that: it
    // restarts at 0 on remount and collides with its own earlier values, so a
    // reader who leaves the room and comes back is served the failed object
    // with no request made at all.
    let fetched = 0
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () => {
        fetched += 1
        return new HttpResponse(PNG, {
          headers: { 'content-type': 'image/png' },
        })
      }),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const first = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    const cached = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(fetched).toBe(1)
    expect(cached.result).toEqual(first.result)

    media.invalidate(ACCOUNT, 'mxc://hs/abc')
    const refetched = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(fetched).toBe(2)
    expect(refetched.result).toEqual({
      ok: true,
      url: 'blob:1',
      format: null,
    })

    // Two holders still paint the invalidated url, so it must survive until
    // both let go — and then be revoked, since the LRU no longer tracks it.
    expect(revoked).not.toContain('blob:0')
    first.release()
    expect(revoked).not.toContain('blob:0')
    cached.release()
    expect(revoked).toContain('blob:0')
  })

  it('revokes an invalidated entry immediately when nobody holds it', async () => {
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    handle.release()
    expect(revoked).not.toContain('blob:0')

    media.invalidate(ACCOUNT, 'mxc://hs/abc')
    expect(revoked).toContain('blob:0')
  })

  it('leaves an unrelated thumbnail variant alone when invalidating', async () => {
    // `invalidate` takes the same options as `acquire`, so it addresses one
    // cache slot — dropping the full object must not throw away a thumbnail
    // that is still perfectly good.
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const full = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    const thumb = await media.acquire(ACCOUNT, 'mxc://hs/abc', {
      thumbnail: { width: 320, height: 320 },
    })
    full.release()
    thumb.release()

    media.invalidate(ACCOUNT, 'mxc://hs/abc')
    expect(revoked).toContain(String((full.result as { url: string }).url))
    expect(revoked).not.toContain(String((thumb.result as { url: string }).url))
  })

  it('sniffs the fetched bytes so a caller need not trust the declared type', async () => {
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        () =>
          // Declared JPEG, actually PNG. The bytes are the ones that matter.
          new HttpResponse(REAL_PNG, {
            headers: { 'content-type': 'image/jpeg' },
          }),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(handle.result).toEqual({ ok: true, url: 'blob:0', format: 'PNG' })
  })

  it('reads the 422 envelope code without cloning or unbounded buffering', async () => {
    // The read runs while this request still holds one of six media permits,
    // so it is bounded in bytes and time; a body past the cap is treated as
    // "no code" rather than pinning the permit (#363 review).
    const huge = 'x'.repeat(64 * 1024)
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json(
          { error: { code: 'media_undecryptable', message: huge } },
          { status: 422 },
        ),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(handle.result).toEqual({
      ok: false,
      error: { kind: 'network', status: 422 },
    })
  })

  it('classifies a small 422 envelope as undecryptable', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json(
          { error: { code: 'media_undecryptable', message: 'hash mismatch' } },
          { status: 422 },
        ),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(handle.result).toEqual({
      ok: false,
      error: { kind: 'undecryptable', status: 422 },
    })
  })

  it('leaves a 422 with a different code as a generic failure', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, () =>
        HttpResponse.json(
          { error: { code: 'unprocessable', message: 'something else' } },
          { status: 422 },
        ),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(handle.result).toEqual({
      ok: false,
      error: { kind: 'network', status: 422 },
    })
  })

  it('survives a 422 whose body is not an envelope at all', async () => {
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        () => new HttpResponse('<html>gateway</html>', { status: 422 }),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')
    expect(handle.result).toEqual({
      ok: false,
      error: { kind: 'network', status: 422 },
    })
  })
})

describe('createMediaService.fetchBlobUrl', () => {
  it('downloads a fresh, uncached object url the caller owns', async () => {
    serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const first = await media.fetchBlobUrl(ACCOUNT, 'mxc://hs/dl')
    const second = await media.fetchBlobUrl(ACCOUNT, 'mxc://hs/dl')

    // Not cached: each call downloads and mints its own url.
    expect(first).toEqual({ ok: true, url: 'blob:0', format: null })
    expect(second).toEqual({ ok: true, url: 'blob:1', format: null })
  })
})

describe('createMediaService.upload', () => {
  const UPLOAD_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/media/uploads`
  const UPLOAD_ID = '22222222-2222-4222-8222-222222222222'

  /**
   * Capture what the client put on the wire.
   *
   * Deliberately not asserting the *body* bytes here: under vitest's jsdom
   * environment a jsdom `File` is not undici's `Blob`, so undici stringifies it
   * and the request body arrives as the literal `"undefined"` — an artifact of
   * the test environment, not of the client (the `content-type` below still
   * comes through, proving the Blob was recognized as one). Passing a `File` as
   * the request body is the spec'd browser path, so the bytes are asserted where
   * a real browser runs them: `e2e/media-send.spec.ts`.
   */
  function captureUpload(): {
    kind?: string | null
    filename?: string | null
    contentType?: string | null
  } {
    const seen: {
      kind?: string | null
      filename?: string | null
      contentType?: string | null
    } = {}
    server.use(
      http.post(UPLOAD_PATH, ({ request }) => {
        const url = new URL(request.url)
        seen.kind = url.searchParams.get('kind')
        seen.filename = url.searchParams.get('filename')
        seen.contentType = request.headers.get('content-type')
        return HttpResponse.json({ data: { upload_id: UPLOAD_ID } })
      }),
    )
    return seen
  }

  it('stages an image as kind=image with the browser-determined mime', async () => {
    const seen = captureUpload()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const result = await media.upload(
      ACCOUNT,
      new File(['bytes'], 'cat photo.png', { type: 'image/png' }),
    )

    expect(result).toEqual({ ok: true, uploadId: UPLOAD_ID })
    expect(seen.kind).toBe('image')
    expect(seen.filename).toBe('cat photo.png')
    // The server rejects kind=image without an image/* type, so these two must
    // agree — which they do by construction, both coming from `File.type`.
    expect(seen.contentType).toBe('image/png')
  })

  it('stages a non-image as kind=file', async () => {
    const seen = captureUpload()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    await media.upload(
      ACCOUNT,
      new File(['%PDF'], 'notes.pdf', { type: 'application/pdf' }),
    )

    expect(seen.kind).toBe('file')
    expect(seen.contentType).toBe('application/pdf')
  })

  it('stages a kind the caller chose', async () => {
    const seen = captureUpload()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    await media.upload(
      ACCOUNT,
      new File(['moov'], 'clip.mp4', { type: 'video/mp4' }),
      'video',
    )

    expect(seen.kind).toBe('video')
    expect(seen.contentType).toBe('video/mp4')
  })

  it('stages a file the browser could not type as kind=file', async () => {
    const seen = captureUpload()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    await media.upload(ACCOUNT, new File(['x'], 'mystery.bin', { type: '' }))

    // An empty File.type must not become kind=image, and must not send a
    // bogus content-type — the server treats the header as optional.
    expect(seen.kind).toBe('file')
    expect(seen.contentType).toBeNull()
  })

  it('rejects an oversized file without making a request', async () => {
    // No msw handler registered: a request here would fail the suite outright
    // (`onUnhandledRequest: 'error'`), which is exactly the assertion.
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const huge = new File(['x'], 'huge.bin')
    Object.defineProperty(huge, 'size', { value: MAX_UPLOAD_BYTES + 1 })

    const result = await media.upload(ACCOUNT, huge)

    expect(result).toEqual({ ok: false, error: { kind: 'too_large' } })
  })

  it('surfaces the server message when the upload is rejected', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json(
          {
            error: {
              code: 'bad_request',
              message: 'filename must not be empty',
            },
          },
          { status: 400 },
        ),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const result = await media.upload(ACCOUNT, new File(['x'], 'x.bin'))

    expect(result).toEqual({
      ok: false,
      error: {
        kind: 'rejected',
        status: 400,
        message: 'filename must not be empty',
      },
    })
    expect(
      uploadFailureMessage((result as { error: MediaFailure }).error),
    ).toBe('filename must not be empty')
  })

  it('maps a 413 to too_large, preferring the server cap over ours', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json(
          {
            error: {
              code: 'payload_too_large',
              message: 'upload exceeds configured limit of 1024 bytes',
            },
          },
          { status: 413 },
        ),
      ),
    )
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })

    const result = await media.upload(ACCOUNT, new File(['x'], 'x.bin'))

    expect(result).toMatchObject({ ok: false, error: { kind: 'too_large' } })
    expect(
      uploadFailureMessage((result as { error: MediaFailure }).error),
    ).toBe('upload exceeds configured limit of 1024 bytes')
  })

  it('reports a 401 to the auth provider, as the download path does', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json(
          { error: { code: 'unauthorized', message: 'token revoked' } },
          { status: 401 },
        ),
      ),
    )
    const auth = stubAuth()
    const media = createMediaService({ auth, baseUrl: BASE_URL })

    const result = await media.upload(ACCOUNT, new File(['x'], 'x.bin'))

    expect(result).toMatchObject({ ok: false, error: { kind: 'auth' } })
    expect(auth.failures).toBe(1)
  })
})

describe('the transport seam (ADR 0102 § 2)', () => {
  /**
   * Both media paths default to `browserPlatform()`, so msw would keep every
   * other test in this file green even if the injected platform stopped being
   * threaded through. These pin download and upload separately, because they
   * are two distinct `fetch` call sites.
   */
  it('downloads through the injected fetch', async () => {
    const calls: string[] = []
    const injected: typeof globalThis.fetch = async (input) => {
      calls.push(String(input instanceof Request ? input.url : input))
      // Bytes, not a `Blob`. `new Response(blob)` goes through undici's
      // `extractBody`, which calls `.stream()` on the body — and a jsdom
      // `Blob` has no `.stream()`, so the fixture throws `object.stream is
      // not a function` *inside itself*, the service catches it as a network
      // failure, and the test fails on an assertion three lines from the real
      // cause. Which `Blob` is global depends on the jsdom/Node pairing, so
      // this passed on some machines and not others. Same family as the
      // `File`-as-request-body trap in AGENTS.md.
      return new Response(REAL_PNG, { status: 200 })
    }

    const media = createMediaService({
      auth: stubAuth('tok-dl'),
      baseUrl: BASE_URL,
      platform: { ...browserPlatform(), fetch: injected },
    })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/abc')

    expect(calls).toHaveLength(1)
    expect(calls[0]).toContain('/v1/media/')
    expect(handle.result.ok).toBe(true)
  })

  it('uploads through the injected upload, passing its progress on', async () => {
    const media = createMediaService({
      auth: stubAuth('tok-up'),
      baseUrl: BASE_URL,
      platform: uploading(async (url, { headers, body }, onProgress) => {
        expect(url).toContain('/media/uploads?kind=image&filename=x.png')
        expect(headers.get('authorization')).toBe('Bearer tok-up')
        onProgress(1, body.size)
        return Response.json({ data: { upload_id: 'u1' } })
      }),
    })
    const progress = vi.fn()
    const file = new File(['xy'], 'x.png', { type: 'image/png' })

    expect(await media.upload(ACCOUNT, file, 'image', progress)).toEqual({
      ok: true,
      uploadId: 'u1',
    })
    expect(progress.mock.calls).toEqual([[1, 2]])
  })
})

/**
 * A media transfer holds one of the six concurrency permits for its whole
 * life, so "slow" and "never" are not the same failure: unbounded, six
 * requests caught by a network handover pin the pool and stop media across the
 * whole app until the document reloads. The comment on
 * `ERROR_ENVELOPE_MAX_BYTES` already names that hazard for the error-body read;
 * these are the transfers themselves.
 */
describe('the transfer deadline', () => {
  it('abandons a download that never answers', async () => {
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        () => new Promise(() => {}),
      ),
    )
    const media = createMediaService({
      auth: stubAuth(),
      baseUrl: BASE_URL,
      transferTimeoutMs: 40,
    })

    const handle = await media.acquire(ACCOUNT, 'mxc://hs/stuck')

    expect(handle.result).toMatchObject({
      ok: false,
      error: { kind: 'network' },
    })
  })

  /**
   * The failure that actually matters. Six stuck downloads is the whole pool;
   * without a deadline the seventh never runs, no matter how healthy the
   * network is by then.
   */
  it('releases the permits, so media works again afterwards', async () => {
    let stuck = true
    server.use(
      http.get(`${BASE_URL}/v1/media/:account/:server/:media`, async () => {
        if (stuck) {
          await new Promise(() => {})
        }
        return HttpResponse.arrayBuffer(REAL_PNG.buffer as ArrayBuffer, {
          headers: { 'content-type': 'image/png' },
        })
      }),
    )
    const media = createMediaService({
      auth: stubAuth(),
      baseUrl: BASE_URL,
      transferTimeoutMs: 40,
    })

    // Exactly `MAX_CONCURRENT` (6) transfers, each of which would hold its
    // permit forever.
    const wedged = await Promise.all(
      Array.from({ length: 6 }, (_, i) =>
        media.acquire(ACCOUNT, `mxc://hs/wedge-${i}`),
      ),
    )
    expect(wedged.every((handle) => handle.result.ok === false)).toBe(true)

    stuck = false
    const after = await media.acquire(ACCOUNT, 'mxc://hs/after')

    expect(after.result.ok).toBe(true)
  })
})

describe('how an upload ends early (ADR 0150)', () => {
  const file = () => new File([REAL_PNG], 'a.png', { type: 'image/png' })
  const hangs: RawUpload = () => new Promise(() => {})

  it('reports one that stops moving as stalled', async () => {
    const media = createMediaService({
      auth: stubAuth(),
      baseUrl: BASE_URL,
      platform: uploading(hangs),
    })
    const result = await media.upload(ACCOUNT, file())
    expect(result).toEqual({ ok: false, error: { kind: 'stalled' } })
    expect(
      uploadFailureMessage((result as { error: MediaFailure }).error),
    ).toBe('Upload stalled. Check your connection and retry.')
  })

  it('reports a network failure as one', async () => {
    const media = createMediaService({
      auth: stubAuth(),
      baseUrl: BASE_URL,
      platform: uploading(() => Promise.reject(new TypeError('reset'))),
    })
    expect(await media.upload(ACCOUNT, file())).toEqual({
      ok: false,
      error: { kind: 'network' },
    })
  })

  it('does not call a token refresh that timed out a stalled upload', async () => {
    const media = createMediaService({
      auth: {
        ...stubAuth(),
        getToken: () =>
          Promise.reject(new DOMException('refresh', 'TimeoutError')),
      },
      baseUrl: BASE_URL,
      platform: uploading(hangs),
    })
    expect(await media.upload(ACCOUNT, file())).toEqual({
      ok: false,
      error: { kind: 'network' },
    })
  })

  it('ends with the session, and leaves the next session able to upload', async () => {
    const sessionId = signal('old')
    let started = 0
    let stopped = false
    const media = createMediaService({
      auth: { ...stubAuth(), sessionId },
      baseUrl: BASE_URL,
      platform: {
        ...browserPlatform(),
        // The real bounds, so only the session can be what ends it.
        upload: withUploadWatchdog((_url, { signal: ended }) => {
          started += 1
          if (started > 1)
            return Promise.resolve(Response.json({ data: { upload_id: 'u2' } }))
          ended.addEventListener('abort', () => (stopped = true))
          return new Promise(() => {})
        }),
      },
    })
    const old = media.upload(ACCOUNT, file())
    await vi.waitFor(() => expect(started).toBe(1))
    sessionId.value = 'new'
    expect(await old).toEqual({ ok: false, error: { kind: 'auth' } })
    expect(stopped).toBe(true)
    expect(await media.upload(ACCOUNT, file())).toEqual({
      ok: true,
      uploadId: 'u2',
    })
  })
})

describe('bounded preview responses and reader isolation', () => {
  it('rejects oversized declared and streamed bytes before creating an object URL', async () => {
    const auth = stubAuth()
    const media = createMediaService({ auth, baseUrl: BASE_URL })
    for (const declared of [true, false]) {
      server.use(
        http.get(
          `${BASE_URL}/v1/media/:account/:server/:media`,
          () =>
            new HttpResponse(new Uint8Array(17), {
              headers: {
                'content-type': 'image/png',
                ...(declared ? { 'content-length': '17' } : {}),
              },
            }),
        ),
      )
      const handle = await media.acquire(
        ACCOUNT,
        `mxc://hs/large-${declared}`,
        { maxBytes: 16 },
      )
      expect(handle.result).toEqual({ ok: false, error: { kind: 'too_large' } })
      handle.release()
    }
    expect(created).toEqual([])
  })

  it('separates bounded requests from unrestricted cached media', async () => {
    const requests = serveBytes()
    const media = createMediaService({ auth: stubAuth(), baseUrl: BASE_URL })
    const full = await media.acquire(ACCOUNT, 'mxc://hs/image')
    const bounded = await media.acquire(ACCOUNT, 'mxc://hs/image', {
      maxBytes: 1,
    })
    expect(full.result.ok).toBe(true)
    expect(bounded.result.ok).toBe(false)
    expect(requests.fetches).toBe(2)
    full.release()
    bounded.release()
  })

  it('does not reuse a previous reader blob or in-flight download after session replacement', async () => {
    let token = 'first'
    const sessionId = signal('first-session')
    let finish!: () => void
    let started!: () => void
    const began = new Promise<void>((resolve) => {
      started = resolve
    })
    const credentials: string[] = []
    server.use(
      http.get(
        `${BASE_URL}/v1/media/:account/:server/:media`,
        async ({ request }) => {
          const credential = request.headers.get('authorization')!
          credentials.push(credential)
          if (credential === 'Bearer first') {
            started()
            await new Promise<void>((resolve) => {
              finish = resolve
            })
          }
          return new HttpResponse(REAL_PNG, {
            headers: { 'content-type': 'image/png' },
          })
        },
      ),
    )
    const media = createMediaService({
      auth: { ...stubAuth(), getToken: () => token, sessionId },
      baseUrl: BASE_URL,
    })
    const old = media.acquire(ACCOUNT, 'mxc://hs/image')
    await began
    token = 'second'
    sessionId.value = 'second-session'
    const current = await media.acquire(ACCOUNT, 'mxc://hs/image')
    finish()
    const previous = await old
    expect(previous.result).not.toEqual(current.result)
    const cached = await media.acquire(ACCOUNT, 'mxc://hs/image')
    expect(cached.result).toEqual(current.result)
    expect(credentials).toEqual(['Bearer first', 'Bearer second'])
    previous.release()
    current.release()
    cached.release()
  })
})

it('turns credential acquisition failure into a media result rather than rejecting the hook', async () => {
  const media = createMediaService({
    auth: {
      ...stubAuth(),
      getToken: async () => {
        throw new Error('credential unavailable')
      },
    },
    baseUrl: BASE_URL,
  })
  const handle = await media.acquire(ACCOUNT, 'mxc://hs/image')
  expect(handle.result).toEqual({ ok: false, error: { kind: 'auth' } })
})

it('does not let a late previous-token 401 clear the current session', async () => {
  let token = 'old'
  let finish!: () => void
  let started!: () => void
  const began = new Promise<void>((resolve) => {
    started = resolve
  })
  const auth = {
    ...stubAuth(),
    getToken: () => token,
    peekToken: () => token,
    onAuthFailure: vi.fn(),
  }
  server.use(
    http.get(`${BASE_URL}/v1/media/:account/:server/:media`, async () => {
      started()
      await new Promise<void>((resolve) => {
        finish = resolve
      })
      return new HttpResponse(null, { status: 401 })
    }),
  )
  const media = createMediaService({ auth, baseUrl: BASE_URL })
  const pending = media.acquire(ACCOUNT, 'mxc://hs/image')
  await began
  token = 'new'
  finish()
  expect((await pending).result).toEqual({
    ok: false,
    error: { kind: 'auth', status: 401 },
  })
  expect(auth.onAuthFailure).not.toHaveBeenCalled()
})

describe('preview review regressions', () => {
  it('serves cached media without consulting a stalled or failing credential refresh', async () => {
    const requests = serveBytes()
    const auth = stubAuth()
    const media = createMediaService({ auth, baseUrl: BASE_URL })
    const first = await media.acquire(ACCOUNT, 'mxc://hs/warm')
    const refresh = vi
      .spyOn(auth, 'getToken')
      .mockRejectedValue(new Error('temporary refresh failure'))
    const cached = await media.acquire(ACCOUNT, 'mxc://hs/warm')
    expect(cached.result).toEqual(first.result)
    expect(refresh).not.toHaveBeenCalled()
    expect(requests.fetches).toBe(1)
    first.release()
    cached.release()
  })

  it('keeps cached media through access-token rotation', async () => {
    const requests = serveBytes()
    let token = 'old'
    const auth = { ...stubAuth(), getToken: () => token }
    const media = createMediaService({ auth, baseUrl: BASE_URL })
    const first = await media.acquire(ACCOUNT, 'mxc://hs/rotation')
    token = 'refreshed'
    const cached = await media.acquire(ACCOUNT, 'mxc://hs/rotation')
    expect(cached.result).toEqual(first.result)
    expect(requests.fetches).toBe(1)
    first.release()
    cached.release()
  })

  it('reads queued credentials only after a media permit is available', async () => {
    let token = 'old'
    const release: (() => void)[] = []
    const seen: (string | null)[] = []
    const media = createMediaService({
      auth: { ...stubAuth(), getToken: () => token },
      baseUrl: BASE_URL,
      platform: {
        ...browserPlatform(),
        fetch: vi.fn(async (_input, init) => {
          seen.push(new Headers(init?.headers).get('authorization'))
          if (seen.length <= 6)
            await new Promise<void>((resolve) => release.push(resolve))
          return new Response(REAL_PNG, {
            headers: { 'content-type': 'image/png' },
          })
        }),
      },
    })
    const running = Array.from({ length: 6 }, (_, i) =>
      media.acquire(ACCOUNT, `mxc://hs/queue-${i}`),
    )
    await vi.waitFor(() => expect(seen).toHaveLength(6))
    const queued = media.acquire(ACCOUNT, 'mxc://hs/queued')
    token = 'refreshed'
    release.forEach((finish) => finish())
    const handles = await Promise.all([...running, queued])
    expect(seen[6]).toBe('Bearer refreshed')
    handles.forEach((handle) => handle.release())
  })

  it('reads a bounded buffered body when the transport exposes no stream', async () => {
    const bytes = new Uint8Array(REAL_PNG)
    const media = createMediaService({
      auth: stubAuth(),
      baseUrl: BASE_URL,
      platform: {
        ...browserPlatform(),
        fetch: async () =>
          ({
            ok: true,
            status: 200,
            body: null,
            headers: new Headers({ 'content-type': 'image/png' }),
            arrayBuffer: async () => bytes.buffer,
          }) as Response,
      },
    })
    const handle = await media.acquire(ACCOUNT, 'mxc://hs/buffered', {
      maxBytes: 16,
    })
    expect(handle.result).toMatchObject({ ok: true, format: 'PNG' })
    handle.release()
  })
})

it('does not send an unauthenticated request when refresh temporarily yields no token', async () => {
  const fetch = vi.fn()
  const media = createMediaService({
    auth: { ...stubAuth(), getToken: () => null },
    baseUrl: BASE_URL,
    platform: { ...browserPlatform(), fetch },
  })
  expect(
    (await media.acquire(ACCOUNT, 'mxc://hs/no-credential')).result,
  ).toEqual({ ok: false, error: { kind: 'auth' } })
  expect(fetch).not.toHaveBeenCalled()
})

it('classifies a 401 without a second asynchronous credential lookup', async () => {
  const auth = {
    ...stubAuth(),
    getToken: vi
      .fn()
      .mockResolvedValueOnce('current')
      .mockRejectedValue(new Error('refresh rejected')),
    peekToken: () => 'current',
    onAuthFailure: vi.fn(),
  }
  const media = createMediaService({
    auth,
    baseUrl: BASE_URL,
    platform: {
      ...browserPlatform(),
      fetch: async () => new Response(null, { status: 401 }),
    },
  })
  expect((await media.acquire(ACCOUNT, 'mxc://hs/401')).result).toEqual({
    ok: false,
    error: { kind: 'auth', status: 401 },
  })
  expect(auth.getToken).toHaveBeenCalledOnce()
  expect(auth.onAuthFailure).toHaveBeenCalledOnce()
})

it('does not let an old session completion remove the new in-flight download', async () => {
  const sessionId = signal('old')
  const complete: (() => void)[] = []
  const fetch = vi.fn(async () => {
    await new Promise<void>((resolve) => complete.push(resolve))
    return new Response(REAL_PNG, { headers: { 'content-type': 'image/png' } })
  })
  const media = createMediaService({
    auth: { ...stubAuth(), sessionId },
    baseUrl: BASE_URL,
    platform: { ...browserPlatform(), fetch },
  })
  const old = media.acquire(ACCOUNT, 'mxc://hs/shared')
  await vi.waitFor(() => expect(complete).toHaveLength(1))
  sessionId.value = 'new'
  const current = media.acquire(ACCOUNT, 'mxc://hs/shared')
  await vi.waitFor(() => expect(complete).toHaveLength(2))
  complete[0]!()
  expect((await old).result.ok).toBe(false)
  const joined = media.acquire(ACCOUNT, 'mxc://hs/shared')
  expect(fetch).toHaveBeenCalledTimes(2)
  complete[1]!()
  const [first, second] = await Promise.all([current, joined])
  expect(first.result.ok).toBe(true)
  expect(second.result).toEqual(first.result)
  expect(fetch).toHaveBeenCalledTimes(2)
  first.release()
  second.release()
})

it('enforces byte limits and error-envelope parsing on buffered transports', async () => {
  const bytes = new TextEncoder().encode(
    JSON.stringify({
      error: { code: 'media_undecryptable', message: 'Unavailable' },
    }),
  )
  const fetch = async () =>
    ({
      ok: false,
      status: 422,
      body: null,
      headers: new Headers(),
      arrayBuffer: async () => bytes.buffer,
    }) as Response
  const media = createMediaService({
    auth: stubAuth(),
    baseUrl: BASE_URL,
    platform: { ...browserPlatform(), fetch },
  })
  expect((await media.acquire(ACCOUNT, 'mxc://hs/error')).result).toMatchObject(
    { ok: false, error: { kind: 'undecryptable' } },
  )
  const buffered = createMediaService({
    auth: stubAuth(),
    baseUrl: BASE_URL,
    platform: {
      ...browserPlatform(),
      fetch: async () =>
        ({ ...(await fetch()), ok: true, status: 200 }) as Response,
    },
  })
  expect(
    (await buffered.acquire(ACCOUNT, 'mxc://hs/too-big', { maxBytes: 4 }))
      .result,
  ).toMatchObject({ ok: false, error: { kind: 'too_large' } })
})

describe('uploadKind (ADR 0142 § 1)', () => {
  const typed = (type: string) => new File(['x'], 'f', { type })
  const ALL = ['image', 'file', 'video', 'audio'] as const

  it('stages video and audio as their own kinds when the server lists them', () => {
    expect(uploadKind(typed('video/quicktime'), ALL)).toBe('video')
    expect(uploadKind(typed('audio/mpeg'), ALL)).toBe('audio')
    expect(uploadKind(typed('image/heic'), ALL)).toBe('image')
    expect(uploadKind(typed('application/pdf'), ALL)).toBe('file')
    expect(uploadKind(typed(''), ALL)).toBe('file')
  })

  it('falls back to file when the server does not list them, or is not known', () => {
    // An older server rejects kind=video while staging (ADR 0142 § 1).
    expect(uploadKind(typed('video/mp4'), ['image', 'file'])).toBe('file')
    expect(uploadKind(typed('audio/mp4'), ['image', 'file', 'video'])).toBe(
      'file',
    )
    expect(uploadKind(typed('video/mp4'), null)).toBe('file')
    expect(uploadKind(typed('video/mp4'))).toBe('file')
    expect(uploadKind(typed('image/png'))).toBe('image')
  })
})
