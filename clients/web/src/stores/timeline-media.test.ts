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
import { signal } from '@preact/signals'
import { createApiClient } from '../api/client'
import { eventMedia } from '../media/event-media'
import { probeAudio, probeVideo } from '../media/media-probe'
import { probeImage } from '../media/image-probe'
import { probePdf } from '../media/pdf-probe'
import {
  createMediaService,
  type MediaService,
  type UploadResult,
} from '../media/media-service'
import type { MediaSendSupport, MediaUploadKind } from './capabilities'
import { createTimelineStore, type EventDto } from './timeline'

// jsdom decodes no media; `media-probe.test.ts` covers the probe itself.
vi.mock('../media/media-probe', () => ({
  probeVideo: vi.fn(),
  probeAudio: vi.fn(),
}))
// The same for images and PDFs; which files they apply to stays real.
vi.mock('../media/image-probe', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../media/image-probe')>()),
  probeImage: vi.fn(),
}))
vi.mock('../media/pdf-probe', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../media/pdf-probe')>()),
  probePdf: vi.fn(),
}))

/**
 * The media-send path (ADR 0065): stage the bytes, claim them with
 * `send-media`, and reconcile the optimistic echo — the same echo machinery a
 * text send uses, so these tests lean on it rather than re-proving it.
 */

const BASE_URL = 'http://axon.test'
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!room:hs'
const UPLOAD_ID = '22222222-2222-4222-8222-222222222222'
const UPLOAD_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/media/uploads`
const SEND_MEDIA_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/send-media`
const EVENTS_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`
const TIMELINE_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

let revoked: string[]
beforeEach(() => {
  revoked = []
  vi.spyOn(URL, 'createObjectURL').mockImplementation(() => 'blob:preview')
  vi.spyOn(URL, 'revokeObjectURL').mockImplementation((url) => {
    revoked.push(url)
  })
})
afterEach(() => vi.restoreAllMocks())

function makeStore(
  threadRoot?: string,
  support?: MediaSendSupport,
  upload?: MediaService['upload'],
) {
  const auth = {
    getToken: () => 'tok-test',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const api = createApiClient(auth, BASE_URL)
  const real = createMediaService({ auth, baseUrl: BASE_URL })
  const media = upload === undefined ? real : { ...real, upload }
  return createTimelineStore(api, media, ACCOUNT, ROOM, threadRoot, support)
}

function confirmed(id: string, body: string): EventDto {
  return {
    account_id: ACCOUNT,
    event_id: id,
    room_id: ROOM,
    sender: '@me:hs',
    origin_ts: Date.now(),
    arrival_order: 100,
    type: 'm.room.message',
    body,
    content: { msgtype: 'm.image', body, url: 'mxc://hs/abc' },
    redacted: false,
    edited: false,
    edit_count: 0,
  } as unknown as EventDto
}

/** The happy path: both endpoints succeed, the confirmed event is fetchable. */
function serveSuccess(): { sendBody: () => unknown } {
  let sendBody: unknown
  server.use(
    http.post(UPLOAD_PATH, () =>
      HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
    ),
    http.post(SEND_MEDIA_PATH, async ({ request }) => {
      sendBody = await request.json()
      return HttpResponse.json({ data: { event_id: '$img' } })
    }),
    http.get(EVENTS_PATH, () =>
      HttpResponse.json({ data: confirmed('$img', 'a caption') }),
    ),
  )
  return { sendBody: () => sendBody }
}

const png = () => new File(['bytes'], 'cat.png', { type: 'image/png' })

it('sends formatted staged captions with routing, previews, and durable progress', async () => {
  const store = makeStore('$thread')
  const progress = vi.fn(async () => {})
  const formatted = '<img data-mx-emoticon src="mxc://hs/custom" alt=":cat:">'
  let body: unknown
  let progressAtRequest: unknown
  server.use(
    http.post(SEND_MEDIA_PATH, async ({ request }) => {
      body = await request.json()
      progressAtRequest = [...progress.mock.calls]
      return HttpResponse.json({ data: { event_id: '$staged' } })
    }),
    http.get(EVENTS_PATH, () =>
      HttpResponse.json({ data: confirmed('$staged', ':cat:') }),
    ),
  )
  expect(
    await store.sendStagedMedia(UPLOAD_ID, ':cat:', {
      formattedBody: formatted,
      replyTo: '$reply',
      urlPreviews: [],
      progress,
    }),
  ).toBe(true)
  expect(body).toEqual({
    upload_id: UPLOAD_ID,
    caption: ':cat:',
    format: 'org.matrix.custom.html',
    formatted_body: formatted,
    reply_to: '$reply',
    thread_root: '$thread',
    url_previews: [],
  })
  expect(progressAtRequest).toEqual([['dispatching']])
  expect(progress.mock.calls).toEqual([['dispatching'], ['sent', '$staged']])
})

it('retains an inline formatted caption through media failure and retry even when the caption equals the filename', async () => {
  const store = makeStore()
  const bodies: Record<string, unknown>[] = []
  const formatted = '<img data-mx-emoticon src="mxc://hs/custom" alt=":cat:">'
  server.use(
    http.post(UPLOAD_PATH, () =>
      HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
    ),
    http.post(SEND_MEDIA_PATH, async ({ request }) => {
      bodies.push((await request.json()) as Record<string, unknown>)
      return bodies.length === 1
        ? HttpResponse.json(
            { error: { code: 'forbidden', message: 'Refused' } },
            { status: 403 },
          )
        : HttpResponse.json({ data: { event_id: '$caption' } })
    }),
    http.get(EVENTS_PATH, () =>
      HttpResponse.json({ data: confirmed('$caption', 'cat.png') }),
    ),
  )
  expect(
    await store.sendMedia(png(), {
      caption: 'cat.png',
      formattedBody: formatted,
    }),
  ).toBe(false)
  const echo = store.events.value.find(
    (event) => event.localEcho?.status === 'failed',
  )!
  expect((echo.content as { formatted_body?: string }).formatted_body).toBe(
    formatted,
  )
  expect(await store.retrySend(echo.event_id)).toBe(true)
  expect(bodies).toHaveLength(2)
  for (const body of bodies) {
    expect(body.caption).toBe('cat.png')
    expect(body.format).toBe('org.matrix.custom.html')
    expect(body.formatted_body).toBe(formatted)
  }
})

describe('a retry and an event that arrived before it', () => {
  /** The head holds the first attempt's event, or another send of the file. */
  const serveHead = (events: EventDto[]) =>
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({ data: { events, next_cursor: null } }),
      ),
      http.get(EVENTS_PATH, () => new HttpResponse(null, { status: 404 })),
    )
  const pending = { localEcho: { status: 'pending' } }

  it('is confirmed by the event its first request made', async () => {
    let attempt = 0
    const parked = { ...confirmed('$old', 'old'), arrival_order: 1 }
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      // The first answer is lost; the server joins the retry to its event.
      http.post(SEND_MEDIA_PATH, () =>
        ++attempt === 1
          ? HttpResponse.json(
              { error: { code: 'timeout', message: 'timeout' } },
              { status: 504 },
            )
          : HttpResponse.json({ data: { event_id: '$img' } }),
      ),
    )
    serveHead([parked])
    const store = makeStore()
    // Parked in history, the store sees the event on a head it cannot apply,
    // so the retry starts after the event arrived.
    await store.jumpTo(100)
    expect(await store.sendMedia(png(), { senderId: '@me:hs' })).toBe(false)
    const unsentId = store.events.value[1].event_id
    serveHead([confirmed('$img', 'cat.png')])
    expect(await store.loadLatest()).toBe('declined')

    expect(await store.retrySend(unsentId)).toBe(true)
    // The event could not be fetched, so the retry waits for a page to say so.
    expect(store.events.value).toHaveLength(2)
    expect(store.events.value[1]).toMatchObject(pending)

    store.resumeAtHead()
    await store.loadLatest()
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$img'])
  })

  it('is not confirmed by one when its first attempt never got to send', async () => {
    let attempt = 0
    server.use(
      http.post(UPLOAD_PATH, () =>
        ++attempt === 1
          ? new HttpResponse(null, { status: 502 })
          : new Promise<Response>(() => {}),
      ),
    )
    // The same file, sent again elsewhere while this one was marked failed.
    serveHead([confirmed('$other', 'cat.png')])
    const store = makeStore()
    expect(await store.sendMedia(png(), { senderId: '@me:hs' })).toBe(false)
    const failedId = store.events.value[0].event_id
    await store.loadLatest()

    void store.retrySend(failedId)
    await store.loadLatest()

    expect(store.events.value).toHaveLength(2)
    expect(store.events.value[1]).toMatchObject(pending)
  })
})

describe('an event that settles an unsent file', () => {
  const file = (overrides: object = {}) => ({
    msgtype: 'm.image',
    body: 'a caption',
    filename: 'cat.png',
    url: 'mxc://hs/abc',
    info: { mimetype: 'image/png', size: png().size },
    ...overrides,
  })
  const live = (id: string, content: object) =>
    ({ ...confirmed(id, 'a caption'), content }) as unknown as EventDto

  async function unsent() {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () => new HttpResponse(null, { status: 504 })),
    )
    const store = makeStore()
    await store.sendMedia(png(), { caption: 'a caption', senderId: '@me:hs' })
    expect(store.events.value[0].localEcho?.status).toBe('unknown')
    return store
  }

  it.each([
    ['a text message', { msgtype: 'm.text', body: 'a caption' }],
    ['a file of another type', file({ msgtype: 'm.file' })],
    ['another filename', file({ filename: 'dog.png' })],
    ['another size', file({ info: { size: 9_999 } })],
  ])('is not %s with the same body', async (_, content) => {
    const store = await unsent()

    store.ingestLive(live('$other', content))

    expect(store.events.value).toHaveLength(2)
    // The file is still there to send again.
    expect(store.events.value[0].localEcho?.media?.file.name).toBe('cat.png')
    expect(revoked).toEqual([])
  })

  it('is the same file with the same caption', async () => {
    const store = await unsent()

    store.ingestLive(live('$mine', file()))

    expect(store.events.value.map((e) => e.event_id)).toEqual(['$mine'])
    expect(revoked).toEqual(['blob:preview'])
  })

  it('is a first attempt that came while its retry was uploading', async () => {
    const store = await unsent()
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    server.use(
      http.post(UPLOAD_PATH, async () => {
        await gate
        return new HttpResponse(null, { status: 502 })
      }),
    )
    const retry = store.retrySend(store.events.value[0].event_id)
    store.ingestLive(live('$mine', file()))
    answer()

    expect(await retry).toBe(true)
    expect(store.error.value).toBeNull()
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$mine'])
  })
})

describe('a file whose event another send took', () => {
  /** An unknown send of the file, then one of the same file still uploading. */
  async function resend(upload: Response) {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () => new HttpResponse(null, { status: 504 })),
    )
    const store = makeStore()
    await store.sendMedia(png(), { senderId: '@me:hs' })
    server.use(
      http.post(UPLOAD_PATH, async () => {
        await gate
        return upload
      }),
    )
    const second = store.sendMedia(png(), { senderId: '@me:hs' })
    store.ingestLive(confirmed('$first', 'cat.png'))
    expect(store.events.value[1].event_id).toBe('$first')
    answer()
    return { store, sent: await second }
  }

  it('comes back with its preview when its upload fails', async () => {
    const { store, sent } = await resend(
      new HttpResponse(null, { status: 502 }),
    )

    expect(sent).toBe(false)
    expect(store.events.value).toHaveLength(2)
    const [first, second] = store.events.value
    expect(first.event_id).toBe('$first')
    expect(second.localEcho).toMatchObject({
      status: 'failed',
      media: { previewUrl: 'blob:preview' },
    })
    expect(second.localEcho?.media?.file.name).toBe('cat.png')
    // Two for the settled echoes; the one that came back made its own.
    expect(URL.createObjectURL).toHaveBeenCalledTimes(3)
    expect(revoked).toHaveLength(2)
  })

  it('comes back with what its request sent, for a retry to repeat', async () => {
    const txnIds: unknown[] = []
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, async ({ request }) => {
        txnIds.push(((await request.json()) as { txn_id: string }).txn_id)
        return new HttpResponse(null, { status: 504 })
      }),
    )
    const store = makeStore()
    const sending = store.sendMedia(png(), { senderId: '@me:hs' })
    // Too old to be this send, so the lost answer brings the echo back.
    const old = confirmed('$old', 'cat.png')
    store.ingestLive({ ...old, origin_ts: old.origin_ts - 3_600_000 })
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$old'])

    expect(await sending).toBe(false)
    const echo = store.events.value[1]
    expect(echo.localEcho?.status).toBe('unknown')
    expect(echo.localEcho?.media?.plan.sent).toBeDefined()
    await store.retrySend(echo.event_id)

    expect(txnIds).toHaveLength(2)
    expect(txnIds[1]).toBe(txnIds[0])
  })
})

describe('a filename the server shortens', () => {
  const pathNamed = () =>
    new File(['bytes'], ' a\\b.png ', { type: 'image/png' })

  it.each([
    ['with a caption', 'a caption'],
    ['with no caption', undefined],
  ])('still matches its event %s', async (_, caption) => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () => new HttpResponse(null, { status: 504 })),
    )
    const store = makeStore()
    const file = pathNamed()
    await store.sendMedia(file, { caption, senderId: '@me:hs' })
    const [echo] = store.events.value
    expect(echo.localEcho?.status).toBe('unknown')
    expect(eventMedia(echo)?.media).toMatchObject({
      filename: 'b.png',
      caption: caption ?? null,
    })

    const body = caption ?? 'b.png'
    store.ingestLive({
      ...confirmed('$mine', body),
      content: {
        msgtype: 'm.image',
        body,
        filename: 'b.png',
        url: 'mxc://hs/abc',
        info: { size: file.size },
      },
    } as unknown as EventDto)

    expect(store.events.value.map((e) => e.event_id)).toEqual(['$mine'])
  })

  it('is not sent as a caption by a retry', async () => {
    const seen = serveSuccess()
    server.use(
      http.post(
        SEND_MEDIA_PATH,
        () => new HttpResponse(null, { status: 504 }),
        {
          once: true,
        },
      ),
    )
    const store = makeStore()
    await store.sendMedia(pathNamed(), { senderId: '@me:hs' })
    await store.retrySend(store.events.value[0].event_id)

    expect(seen.sendBody()).toMatchObject({ caption: null })
  })
})

describe('sendMedia', () => {
  it('echoes the image locally, then claims the staged upload and reconciles', async () => {
    const seen = serveSuccess()
    const store = makeStore()

    const result = store.sendMedia(png(), {
      caption: 'a caption',
      senderId: '@me:hs',
    })

    // The echo renders synchronously — the whole point of not waiting out an
    // upload's transfer time in silence.
    expect(store.events.value).toHaveLength(1)
    const echo = store.events.value[0]
    expect(echo.localEcho?.status).toBe('pending')
    expect(echo.localEcho?.media?.previewUrl).toBe('blob:preview')
    expect(echo.localEcho?.media?.kind).toBe('image')
    expect(echo.body).toBe('a caption')

    expect(await result).toBe(true)

    expect(seen.sendBody()).toEqual({
      upload_id: UPLOAD_ID,
      caption: 'a caption',
      reply_to: null,
      thread_root: null,
      // Sent to any server; only one with `send_media_thumbnails` uses it.
      txn_id: expect.stringMatching(/^[A-Za-z0-9._~-]{1,64}$/),
    })
    // The echo is gone, replaced by the server's event — and its preview url
    // with it, since the confirmed event renders from the media proxy.
    expect(store.events.value).toHaveLength(1)
    expect(store.events.value[0].event_id).toBe('$img')
    expect(store.events.value[0].localEcho).toBeUndefined()
    expect(revoked).toEqual(['blob:preview'])
  })

  it('uses the filename as the echo body when there is no caption', async () => {
    serveSuccess()
    const store = makeStore()

    const result = store.sendMedia(png())

    // The server falls back to the filename for the event body, so the echo
    // must too — that identity is what lets the live frame confirm the echo.
    expect(store.events.value[0].body).toBe('cat.png')
    await result
  })

  it('carries reply and thread relations exactly as a text send does', async () => {
    const seen = serveSuccess()
    const store = makeStore('$root')

    await store.sendMedia(png(), { replyTo: '$parent' })

    expect(seen.sendBody()).toMatchObject({
      reply_to: '$parent',
      thread_root: '$root',
    })
  })

  it('stages a non-image as an m.file echo with no preview', async () => {
    serveSuccess()
    const store = makeStore()

    const result = store.sendMedia(
      new File(['%PDF'], 'notes.pdf', { type: 'application/pdf' }),
    )

    const echo = store.events.value[0]
    expect(echo.localEcho?.media?.kind).toBe('file')
    expect(echo.localEcho?.media?.previewUrl).toBeNull()
    expect((echo.content as unknown as { msgtype: string }).msgtype).toBe(
      'm.file',
    )
    await result
  })

  it('keeps the file on a failed upload, and retries with the same bytes', async () => {
    let uploads = 0
    server.use(
      http.post(UPLOAD_PATH, () => {
        uploads += 1
        return uploads === 1
          ? HttpResponse.json(
              { error: { code: 'bad_gateway', message: 'homeserver down' } },
              { status: 502 },
            )
          : HttpResponse.json({ data: { upload_id: UPLOAD_ID } })
      }),
      http.post(SEND_MEDIA_PATH, () =>
        HttpResponse.json({ data: { event_id: '$img' } }),
      ),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({ data: confirmed('$img', 'cat.png') }),
      ),
    )
    const store = makeStore()

    expect(await store.sendMedia(png())).toBe(false)

    // A failed upload must not cost the user the file they picked.
    const failed = store.events.value[0]
    expect(failed.localEcho?.status).toBe('failed')
    expect(failed.localEcho?.media?.file.name).toBe('cat.png')
    expect(store.error.value).toBe('Upload failed')

    expect(await store.retrySend(failed.event_id)).toBe(true)

    expect(uploads).toBe(2)
    expect(store.events.value).toHaveLength(1)
    expect(store.events.value[0].event_id).toBe('$img')
  })

  it('marks the echo failed when the send-media mutation is rejected', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () =>
        HttpResponse.json(
          { error: { code: 'not_found', message: 'unknown upload' } },
          { status: 404 },
        ),
      ),
    )
    const store = makeStore()

    expect(await store.sendMedia(png())).toBe(false)

    expect(store.events.value[0].localEcho?.status).toBe('failed')
    expect(store.error.value).toBe('unknown upload')
    // Retained for the retry — the staged upload is re-made from the file.
    expect(store.events.value[0].localEcho?.media?.file).toBeInstanceOf(File)
  })

  it('revokes the preview url when a failed echo is discarded', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json(
          { error: { code: 'bad_request', message: 'nope' } },
          { status: 400 },
        ),
      ),
    )
    const store = makeStore()
    await store.sendMedia(png())

    store.discardSend(store.events.value[0].event_id)

    expect(store.events.value).toHaveLength(0)
    expect(revoked).toEqual(['blob:preview'])
  })

  it('drops the echo — and its preview — when a live frame confirms the send first', async () => {
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () => {
        // The bus beats our own reconcile: the frame lands while the mutation's
        // response is still in flight (WCR-07).
        store.ingestLive(confirmed('$img', 'cat.png'))
        return HttpResponse.json({ data: { event_id: '$img' } })
      }),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({ data: confirmed('$img', 'cat.png') }),
      ),
    )
    const store = makeStore()

    expect(await store.sendMedia(png(), { senderId: '@me:hs' })).toBe(true)

    // Exactly once in the slice, not twice.
    expect(store.events.value).toHaveLength(1)
    expect(store.events.value[0].event_id).toBe('$img')
    expect(revoked).toEqual(['blob:preview'])
  })
})

describe('upload progress (ADR 0150 § 5)', () => {
  /** Uploads a test moves and ends by hand, in the order they started. */
  function heldUploads() {
    const uploads: {
      name: string
      progress: ((sent: number, total: number) => void) | undefined
      end: (result: UploadResult) => void
    }[] = []
    const upload: MediaService['upload'] = (_account, file, _kind, progress) =>
      new Promise((end) => uploads.push({ name: file.name, progress, end }))
    return { uploads, upload }
  }

  it("holds the original's percentage only while it uploads", async () => {
    serveSuccess()
    const { uploads, upload } = heldUploads()
    const store = makeStore(undefined, undefined, upload)
    const sending = store.sendMedia(png())
    await vi.waitFor(() => expect(uploads).toHaveLength(1))
    const localId = store.events.value[0].event_id
    const slice = store.events.value
    expect(store.uploadProgress.value.size).toBe(0)

    uploads[0].progress!(427, 1000)
    expect([...store.uploadProgress.value]).toEqual([[localId, 42]])
    // The same whole percent changes nothing a row could render for.
    const at42 = store.uploadProgress.value
    uploads[0].progress!(429, 1000)
    expect(store.uploadProgress.value).toBe(at42)
    expect(store.events.value).toBe(slice)

    uploads[0].end({ ok: true, uploadId: UPLOAD_ID })
    await vi.waitFor(() => expect(store.uploadProgress.value.size).toBe(0))
    expect(await sending).toBe(true)
  })

  it('holds no percentage when the only report is the whole file', async () => {
    serveSuccess()
    const { uploads, upload } = heldUploads()
    const store = makeStore(undefined, undefined, upload)
    const sending = store.sendMedia(png())
    await vi.waitFor(() => expect(uploads).toHaveLength(1))

    uploads[0].progress!(1000, 1000)
    expect(store.uploadProgress.value.size).toBe(0)

    uploads[0].end({ ok: true, uploadId: UPLOAD_ID })
    expect(await sending).toBe(true)
  })

  it('goes on to 100 once a part of the file was reported', async () => {
    serveSuccess()
    const { uploads, upload } = heldUploads()
    const store = makeStore(undefined, undefined, upload)
    const sending = store.sendMedia(png())
    await vi.waitFor(() => expect(uploads).toHaveLength(1))
    const localId = store.events.value[0].event_id

    uploads[0].progress!(500, 1000)
    uploads[0].progress!(1000, 1000)
    expect([...store.uploadProgress.value]).toEqual([[localId, 100]])

    uploads[0].end({ ok: true, uploadId: UPLOAD_ID })
    expect(await sending).toBe(true)
  })

  it('marks a stalled echo, forgets its progress, and uploads again on Retry', async () => {
    serveSuccess()
    const { uploads, upload } = heldUploads()
    const store = makeStore(undefined, undefined, upload)
    const sending = store.sendMedia(png())
    await vi.waitFor(() => expect(uploads).toHaveLength(1))
    uploads[0].progress!(1, 2)
    uploads[0].end({ ok: false, error: { kind: 'stalled' } })
    expect(await sending).toBe(false)

    const failed = store.events.value[0]
    expect(failed.localEcho).toMatchObject({
      status: 'failed',
      uploadStalled: true,
    })
    expect(store.uploadProgress.value.size).toBe(0)
    expect(store.error.value).toMatch(/^Upload stalled/)

    const retrying = store.retrySend(failed.event_id)
    await vi.waitFor(() => expect(uploads).toHaveLength(2))
    expect(store.events.value[0].localEcho?.uploadStalled).toBeUndefined()
    uploads[1].end({ ok: true, uploadId: UPLOAD_ID })
    expect(await retrying).toBe(true)
  })

  it('reports none for a poster', async () => {
    serveSuccess()
    vi.mocked(probeVideo).mockResolvedValue({
      info: { width: 1, height: 1, duration_ms: 1 },
      poster: new Blob(['jpg'], { type: 'image/jpeg' }),
    })
    const { uploads, upload } = heldUploads()
    const store = makeStore(
      undefined,
      {
        mediaUploadKinds: signal<readonly MediaUploadKind[] | null>(['video']),
        sendMediaThumbnails: signal(true),
      } as unknown as MediaSendSupport,
      upload,
    )
    const sending = store.sendMedia(
      new File(['moov'], 'clip.mp4', { type: 'video/mp4' }),
    )
    await vi.waitFor(() => expect(uploads).toHaveLength(2))
    const poster = uploads.find((u) => u.name === 'thumbnail.jpg')!
    const original = uploads.find((u) => u.name === 'clip.mp4')!
    expect(poster.progress).toBeUndefined()
    expect(original.progress).toBeDefined()
    for (const each of uploads) each.end({ ok: true, uploadId: UPLOAD_ID })
    expect(await sending).toBe(true)
  })
})

/**
 * Multi-image send (ADR 0081). Matrix carries no album marker (#130), so a
 * batch is N independent events whose order the *server* assigns at send time
 * — which is why the uploads run sequentially rather than in parallel.
 */
describe('sendMediaBatch', () => {
  const files = (...names: string[]) =>
    names.map((name) => new File(['bytes'], name, { type: 'image/png' }))

  /** Records send order, and lets each send be resolved on demand. */
  function serveBatch(): { sends: () => unknown[] } {
    const sends: unknown[] = []
    let n = 0
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, async ({ request }) => {
        const body = await request.json()
        sends.push(body)
        n += 1
        return HttpResponse.json({ data: { event_id: `$img${n}` } })
      }),
      // Body echoes the id, so slice order is readable in assertions.
      http.get(EVENTS_PATH, ({ params }) =>
        HttpResponse.json({
          data: confirmed(String(params.eventId), String(params.eventId)),
        }),
      ),
    )
    return { sends: () => sends }
  }

  it('pushes every echo before any bytes move, so the gallery appears at once', async () => {
    serveBatch()
    const store = makeStore()
    const pending = store.sendMediaBatch(files('a.png', 'b.png', 'c.png'))

    // Synchronously, before awaiting: all three are already in the slice.
    expect(store.events.value).toHaveLength(3)
    expect(
      store.events.value.every((e) => e.localEcho?.status === 'pending'),
    ).toBe(true)
    await pending
  })

  it('uploads sequentially, preserving the order the user picked', async () => {
    // Not a simplification: the server assigns room order at send time, so
    // parallel uploads would shuffle the batch.
    const { sends } = serveBatch()
    const store = makeStore()
    await store.sendMediaBatch(files('a.png', 'b.png', 'c.png'))

    expect(sends()).toHaveLength(3)
    // Order preserved, and the slice reflects it.
    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$img1',
      '$img2',
      '$img3',
    ])
  })

  it('captions and replies to the first image only', async () => {
    // Thread membership is a destination, not a decoration — but N reply
    // blocks would look wrong and break the gallery run (ADR 0081).
    const { sends } = serveBatch()
    const store = makeStore()
    await store.sendMediaBatch(files('a.png', 'b.png'), {
      caption: 'look at these',
      formattedBody:
        'look <img data-mx-emoticon src="mxc://hs/custom" alt=":custom:">',
      replyTo: '$parent',
    })

    const bodies = sends() as {
      caption: unknown
      reply_to: unknown
      formatted_body?: string
    }[]
    expect(bodies[0].caption).toBe('look at these')
    expect(bodies[0].reply_to).toBe('$parent')
    expect(bodies[0].formatted_body).toContain('mxc://hs/custom')
    expect(bodies[1].caption).toBeNull()
    expect(bodies[1].reply_to).toBeNull()
    expect(bodies[1].formatted_body).toBeUndefined()
  })

  it('applies the thread root to every image', async () => {
    const { sends } = serveBatch()
    const store = makeStore('$root')
    await store.sendMediaBatch(files('a.png', 'b.png'))

    const roots = sends().map(
      (b) => (b as { thread_root: unknown }).thread_root,
    )
    expect(roots).toEqual(['$root', '$root'])
  })

  it('marks each echo with its position, for display only', async () => {
    serveBatch()
    const store = makeStore()
    const pending = store.sendMediaBatch(files('a.png', 'b.png', 'c.png'))

    expect(store.events.value.map((e) => e.localEcho?.batch)).toEqual([
      { index: 0, total: 3 },
      { index: 1, total: 3 },
      { index: 2, total: 3 },
    ])
    await pending
  })

  it('leaves a single send unmarked, so a retry cannot claim a batch', async () => {
    serveBatch()
    const store = makeStore()
    const pending = store.sendMediaBatch(files('only.png'))
    expect(store.events.value[0].localEcho?.batch).toBeUndefined()
    await pending
  })

  it('continues past a failure and reports how much of the batch it covers', async () => {
    let sends = 0
    server.use(
      http.post(UPLOAD_PATH, () =>
        HttpResponse.json({ data: { upload_id: UPLOAD_ID } }),
      ),
      http.post(SEND_MEDIA_PATH, () => {
        sends += 1
        // The middle one fails; the others must still go.
        return sends === 2
          ? HttpResponse.json(
              { error: { code: 'forbidden', message: 'nope' } },
              { status: 403 },
            )
          : HttpResponse.json({ data: { event_id: `$img${sends}` } })
      }),
      http.get(EVENTS_PATH, ({ params }) =>
        HttpResponse.json({ data: confirmed(String(params.eventId), 'x') }),
      ),
    )
    const store = makeStore()
    const ok = await store.sendMediaBatch(files('a.png', 'b.png', 'c.png'))

    expect(ok).toBe(false)
    expect(sends).toBe(3)
    // One error slot, so it says how much of the batch failed.
    expect(store.error.value).toContain('1 of 3')
    const failed = store.events.value.filter(
      (e) => e.localEcho?.status === 'failed',
    )
    expect(failed).toHaveLength(1)
  })

  it('keeps the batch in room order when a live frame confirms one mid-flight', async () => {
    // The hazard ADR 0081 flagged: a WS frame confirming image 1 can beat its
    // own reconcile, and `ingestLive` appends at the tail — which would put
    // image 1 *after* the rest.
    serveBatch()
    const store = makeStore()
    // The sender must match, or the frame reads as a new event rather than a
    // confirmation and the race never happens.
    const pending = store.sendMediaBatch(files('a.png', 'b.png', 'c.png'), {
      senderId: '@me:hs',
    })
    const firstEchoBody = store.events.value[0].localEcho!.body

    store.ingestLive(confirmed('$img1', firstEchoBody))
    await pending

    // Image 1 must stay first, however it was confirmed.
    const order = store.events.value.map((e) => e.body)
    expect(order).toHaveLength(3)
    expect(order[0]).toBe(firstEchoBody)
  })
})

/**
 * Video and audio (ADR 0142 §§ 1, 4 and 7, issue 24): their own kinds, and
 * a probe's `info` and poster, only against a server that lists them.
 */
describe('video and audio sends', () => {
  const POSTER_ID = '33333333-3333-4333-8333-333333333333'
  const mov = () =>
    new File(['moov'], 'IMG_9306.mov', { type: 'video/quicktime' })
  const m4a = () => new File(['ftyp'], 'memo.m4a', { type: 'audio/mp4' })
  const poster = () => new Blob(['jpeg'], { type: 'image/jpeg' })
  const VIDEO_INFO = { width: 1920, height: 1080, duration_ms: 31251 }

  function supporting(
    kinds: readonly MediaUploadKind[] | null = [
      'image',
      'file',
      'video',
      'audio',
    ],
    thumbnails: boolean | null = true,
  ): MediaSendSupport {
    return {
      mediaUploadKinds: signal(kinds),
      sendMediaThumbnails: signal(thumbnails),
    }
  }

  /** Every staging request's kind and type, and every send-media body. */
  function serve(
    options: {
      posterStatus?: number
      sendStatus?: () => number
    } = {},
  ) {
    const staged: { kind: string | null; type: string | null }[] = []
    const sends: Record<string, unknown>[] = []
    server.use(
      http.post(UPLOAD_PATH, ({ request }) => {
        const url = new URL(request.url)
        const kind = url.searchParams.get('kind')
        staged.push({ kind, type: request.headers.get('content-type') })
        if (url.searchParams.get('filename')?.startsWith('thumbnail.')) {
          return options.posterStatus === undefined
            ? HttpResponse.json({ data: { upload_id: POSTER_ID } })
            : HttpResponse.json(
                { error: { code: 'x', message: 'no' } },
                { status: options.posterStatus },
              )
        }
        return HttpResponse.json({ data: { upload_id: UPLOAD_ID } })
      }),
      http.post(SEND_MEDIA_PATH, async ({ request }) => {
        sends.push((await request.json()) as Record<string, unknown>)
        const status = options.sendStatus?.() ?? 200
        return status === 200
          ? HttpResponse.json({ data: { event_id: '$vid' } })
          : HttpResponse.json(
              { error: { code: 'gateway_timeout', message: 'slow' } },
              { status },
            )
      }),
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({ data: confirmed('$vid', 'IMG_9306.mov') }),
      ),
    )
    return { staged, sends }
  }

  beforeEach(() => {
    vi.mocked(probeVideo).mockReset()
    vi.mocked(probeAudio).mockReset()
    vi.mocked(probeVideo).mockResolvedValue({
      info: VIDEO_INFO,
      poster: poster(),
    })
    vi.mocked(probeAudio).mockResolvedValue({
      info: { duration_ms: 4200 },
      poster: null,
    })
  })

  it('sends a video as m.video with its info, poster and txn_id', async () => {
    const seen = serve()
    const store = makeStore(undefined, supporting())

    const result = store.sendMedia(mov())
    const echo = store.events.value[0]
    expect(echo.localEcho?.media?.kind).toBe('video')
    expect((echo.content as unknown as { msgtype: string }).msgtype).toBe(
      'm.video',
    )
    expect(await result).toBe(true)

    expect(probeVideo).toHaveBeenCalledTimes(1)
    expect(seen.staged).toEqual(
      expect.arrayContaining([
        { kind: 'video', type: 'video/quicktime' },
        { kind: 'image', type: 'image/jpeg' },
      ]),
    )
    expect(seen.sends).toEqual([
      {
        upload_id: UPLOAD_ID,
        caption: null,
        reply_to: null,
        thread_root: null,
        info: VIDEO_INFO,
        thumbnail_upload_id: POSTER_ID,
        txn_id: expect.any(String),
      },
    ])
  })

  it('sends audio as m.audio with its duration and no thumbnail', async () => {
    const seen = serve()
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(m4a())).toBe(true)

    expect(probeVideo).not.toHaveBeenCalled()
    expect(seen.staged).toEqual([{ kind: 'audio', type: 'audio/mp4' }])
    expect(seen.sends[0]).toMatchObject({ info: { duration_ms: 4200 } })
    expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
  })

  it('stages video as a file, and probes nothing, against an older server', async () => {
    const seen = serve()
    // A server without `media_upload_kinds` or `send_media_thumbnails`.
    const store = makeStore(undefined, supporting(['image', 'file'], false))

    expect(await store.sendMedia(mov())).toBe(true)

    expect(store.events.value[0].localEcho).toBeUndefined()
    expect(probeVideo).not.toHaveBeenCalled()
    expect(seen.staged).toEqual([{ kind: 'file', type: 'video/quicktime' }])
    expect(seen.sends[0]).not.toHaveProperty('info')
    expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
  })

  it('treats capabilities not yet known as an older server', async () => {
    const seen = serve()
    const store = makeStore(undefined, supporting(null, null))

    await store.sendMedia(mov())

    expect(probeVideo).not.toHaveBeenCalled()
    expect(seen.staged).toEqual([{ kind: 'file', type: 'video/quicktime' }])
  })

  it('uses the new kinds without a poster when the server lists only them', async () => {
    const seen = serve()
    const store = makeStore(undefined, supporting(undefined, false))

    await store.sendMedia(mov())

    expect(probeVideo).not.toHaveBeenCalled()
    expect(seen.staged).toEqual([{ kind: 'video', type: 'video/quicktime' }])
    expect(seen.sends[0]).not.toHaveProperty('info')
  })

  it('sends without info or poster when the probe fails', async () => {
    vi.mocked(probeVideo).mockResolvedValue(null)
    const seen = serve()
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(mov())).toBe(true)

    expect(seen.staged).toEqual([{ kind: 'video', type: 'video/quicktime' }])
    expect(seen.sends[0]).not.toHaveProperty('info')
    expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
  })

  it('keeps the info when only the poster upload fails', async () => {
    const seen = serve({ posterStatus: 502 })
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(mov())).toBe(true)

    expect(seen.sends[0]).toMatchObject({ info: VIDEO_INFO })
    expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
  })

  it('retries with the same txn_id, info and poster, probing once', async () => {
    let attempt = 0
    const seen = serve({ sendStatus: () => (++attempt === 1 ? 504 : 200) })
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(mov())).toBe(false)
    const unsent = store.events.value[0]
    expect(unsent.localEcho?.status).toBe('unknown')

    expect(await store.retrySend(unsent.event_id)).toBe(true)

    expect(probeVideo).toHaveBeenCalledTimes(1)
    expect(seen.sends).toHaveLength(2)
    const [first, second] = seen.sends
    expect(second.txn_id).toBe(first.txn_id)
    expect(second.info).toEqual(first.info)
    expect(second.thumbnail_upload_id).toBe(POSTER_ID)
    // The poster is staged again: the first one went with the failed send.
    expect(seen.staged.filter((s) => s.kind === 'image')).toHaveLength(2)
  })

  it('does not add a thumbnail on retry that the first request lacked', async () => {
    let attempt = 0
    let posterStatus: number | undefined = 502
    const seen = serve({
      sendStatus: () => {
        attempt += 1
        posterStatus = undefined
        return attempt === 1 ? 504 : 200
      },
      get posterStatus() {
        return posterStatus
      },
    })
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(mov())).toBe(false)
    expect(await store.retrySend(store.events.value[0].event_id)).toBe(true)

    // The server answers a retry whose thumbnail differs with a 409, so the
    // retry matches what the first request carried.
    expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
    expect(seen.sends[1]).not.toHaveProperty('thumbnail_upload_id')
    expect(seen.sends[1].info).toEqual(VIDEO_INFO)
    expect(seen.sends[1].txn_id).toBe(seen.sends[0].txn_id)
  })

  it('fails a retry that cannot re-stage the poster its first request carried', async () => {
    let posterStatus: number | undefined
    const seen = serve({
      sendStatus: () => 504,
      get posterStatus() {
        return posterStatus
      },
    })
    const store = makeStore(undefined, supporting())

    // The first request carried a poster, and its outcome is unknown.
    expect(await store.sendMedia(mov())).toBe(false)
    expect(seen.sends).toHaveLength(1)

    // Without the poster, the retry would differ from what the server may
    // remember and be answered 409 forever; it fails before any send.
    posterStatus = 502
    expect(await store.retrySend(store.events.value[0].event_id)).toBe(false)
    expect(seen.sends).toHaveLength(1)
    expect(seen.staged.filter((s) => s.kind === 'video')).toHaveLength(1)

    // The next Retry tries the poster again, and sends it.
    posterStatus = undefined
    await store.retrySend(store.events.value[0].event_id)
    expect(seen.sends).toHaveLength(2)
    expect(seen.sends[1]).toMatchObject({
      thumbnail_upload_id: POSTER_ID,
      txn_id: seen.sends[0].txn_id,
      info: VIDEO_INFO,
    })
  })

  it('retries bare after the server refuses the info or poster', async () => {
    let attempt = 0
    const seen = serve({ sendStatus: () => (++attempt === 1 ? 400 : 200) })
    const store = makeStore(undefined, supporting())

    expect(await store.sendMedia(mov())).toBe(false)
    expect(await store.retrySend(store.events.value[0].event_id)).toBe(true)

    expect(seen.sends[0]).toMatchObject({
      info: VIDEO_INFO,
      thumbnail_upload_id: POSTER_ID,
    })
    expect(seen.sends[1]).not.toHaveProperty('info')
    expect(seen.sends[1]).not.toHaveProperty('thumbnail_upload_id')
    expect(seen.staged.filter((s) => s.kind === 'image')).toHaveLength(1)
  })

  it('gives each send in a batch its own txn_id', async () => {
    const seen = serve()
    const store = makeStore(undefined, supporting())

    await store.sendMediaBatch([mov(), mov()])

    expect(seen.sends).toHaveLength(2)
    expect(seen.sends[0].txn_id).not.toBe(seen.sends[1].txn_id)
  })

  /**
   * Images the server cannot decode and PDFs (ADR 0142 § 7, issue 1209):
   * the same probe-and-stage path as a video's poster.
   */
  describe('client thumbnails for HEIC and PDF', () => {
    const heic = () =>
      new File(['ftypheic'], 'IMG_0001.HEIC', { type: 'image/heic' })
    const pdf = (type = 'application/pdf') =>
      new File(['%PDF-1.7'], 'report.pdf', { type })

    beforeEach(() => {
      vi.mocked(probeImage).mockReset()
      vi.mocked(probePdf).mockReset()
      vi.mocked(probeImage).mockResolvedValue({
        info: { width: 3024, height: 4032 },
        poster: poster(),
      })
      vi.mocked(probePdf).mockResolvedValue({
        info: null,
        poster: new Blob(['jpeg'], { type: 'image/jpeg' }),
      })
    })

    it('sends a HEIC photo with its dimensions and a thumbnail', async () => {
      const seen = serve()
      const store = makeStore(undefined, supporting())

      expect(await store.sendMedia(heic())).toBe(true)

      expect(probeImage).toHaveBeenCalledTimes(1)
      expect(seen.staged).toEqual(
        expect.arrayContaining([
          { kind: 'image', type: 'image/heic' },
          { kind: 'image', type: 'image/jpeg' },
        ]),
      )
      expect(seen.sends[0]).toMatchObject({
        info: { width: 3024, height: 4032 },
        thumbnail_upload_id: POSTER_ID,
      })
    })

    it('stages a thumbnail with transparency as a PNG', async () => {
      vi.mocked(probeImage).mockResolvedValue({
        info: { width: 64, height: 64 },
        poster: new Blob(['png'], { type: 'image/png' }),
      })
      const seen = serve()
      const store = makeStore(undefined, supporting())

      await store.sendMedia(
        new File(['avif'], 'logo.avif', { type: 'image/avif' }),
      )

      expect(seen.staged).toContainEqual({ kind: 'image', type: 'image/png' })
      expect(seen.sends[0]).toMatchObject({ thumbnail_upload_id: POSTER_ID })
    })

    it('leaves the images the server decodes to the server', async () => {
      const seen = serve()
      const store = makeStore(undefined, supporting())

      expect(await store.sendMedia(png())).toBe(true)

      expect(probeImage).not.toHaveBeenCalled()
      expect(seen.staged).toEqual([{ kind: 'image', type: 'image/png' }])
      expect(seen.sends[0]).not.toHaveProperty('info')
      expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
    })

    it('sends a PDF as a file with its first page and no info', async () => {
      const seen = serve()
      const store = makeStore(undefined, supporting())

      expect(await store.sendMedia(pdf())).toBe(true)

      expect(probePdf).toHaveBeenCalledTimes(1)
      expect(seen.staged).toEqual(
        expect.arrayContaining([
          { kind: 'file', type: 'application/pdf' },
          { kind: 'image', type: 'image/jpeg' },
        ]),
      )
      expect(seen.sends[0]).toMatchObject({ thumbnail_upload_id: POSTER_ID })
      expect(seen.sends[0]).not.toHaveProperty('info')
    })

    it('recognises an untyped PDF by its name', async () => {
      serve()
      const store = makeStore(undefined, supporting())

      await store.sendMedia(pdf(''))

      expect(probePdf).toHaveBeenCalledTimes(1)
    })

    it('probes no other file', async () => {
      const seen = serve()
      const store = makeStore(undefined, supporting())

      await store.sendMedia(
        new File(['PK'], 'notes.docx', { type: 'application/msword' }),
      )

      expect(probePdf).not.toHaveBeenCalled()
      expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
    })

    it('sends the PDF bare when no thumbnail could be made', async () => {
      vi.mocked(probePdf).mockResolvedValue(null)
      const seen = serve()
      const store = makeStore(undefined, supporting())

      expect(await store.sendMedia(pdf())).toBe(true)

      expect(seen.staged).toEqual([{ kind: 'file', type: 'application/pdf' }])
      expect(seen.sends[0]).not.toHaveProperty('thumbnail_upload_id')
    })

    it('probes nothing against a server without send_media_thumbnails', async () => {
      const seen = serve()
      const store = makeStore(undefined, supporting(['image', 'file'], false))

      await store.sendMedia(heic())
      await store.sendMedia(pdf())

      expect(probeImage).not.toHaveBeenCalled()
      expect(probePdf).not.toHaveBeenCalled()
      expect(seen.sends.every((send) => !('thumbnail_upload_id' in send))).toBe(
        true,
      )
    })
  })
})
