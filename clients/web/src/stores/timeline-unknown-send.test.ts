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
import { createApiClient } from '../api/client'
import { createMediaService } from '../media/media-service'
import {
  createTimelineStore,
  UNKNOWN_SEND_GRACE_MS,
  type EventDto,
  type TimelineStore,
} from './timeline'

/**
 * A send whose outcome is unknown (issue #1379): axon answered `504`, or no
 * answer came at all, while the homeserver may still finish the send.
 */

const BASE_URL = 'http://axon.test'
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!room:hs'
const ME = '@me:hs'
const ROOM_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId`
const EVENTS_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
beforeEach(() => {
  vi.useFakeTimers({
    toFake: ['setTimeout', 'clearTimeout'],
    shouldAdvanceTime: true,
  })
})
afterEach(() => {
  vi.useRealTimers()
  server.resetHandlers()
})
afterAll(() => server.close())

function makeStore(threadRoot?: string): TimelineStore {
  const auth = {
    getToken: () => 'tok-test',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const api = createApiClient(auth, BASE_URL)
  const media = createMediaService({ auth, baseUrl: BASE_URL })
  return createTimelineStore(api, media, ACCOUNT, ROOM, threadRoot)
}

function event(id: string, order: number, overrides: object = {}): EventDto {
  return {
    account_id: ACCOUNT,
    event_id: id,
    room_id: ROOM,
    sender: ME,
    origin_ts: order,
    arrival_order: order,
    type: 'm.room.message',
    body: 'hello',
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  } as EventDto
}

const timedOut = () =>
  HttpResponse.json(
    { error: { code: 'gateway_timeout', message: 'send timed out' } },
    { status: 504 },
  )
const refused = () =>
  HttpResponse.json(
    { error: { code: 'forbidden', message: 'not allowed' } },
    { status: 403 },
  )
const sent = (id: string) => () => HttpResponse.json({ data: { event_id: id } })

/** Answer each `/send` in turn, repeating the last answer. */
function serveSends(
  ...answers: (() => Response | Promise<Response>)[]
): () => number {
  let calls = 0
  server.use(
    http.post(`${ROOM_PATH}/send`, () => {
      const answer = answers[Math.min(calls, answers.length - 1)]
      calls += 1
      return answer()
    }),
    http.get(EVENTS_PATH, () => new HttpResponse(null, { status: 404 })),
  )
  return () => calls
}

function serveTimeline(...newestFirst: EventDto[]): void {
  server.use(
    http.get(`${ROOM_PATH}/timeline`, ({ request }) => {
      const at = new URL(request.url).searchParams.get('at_ts')
      const events = newestFirst.filter(
        (e) => at === null || e.origin_ts <= Number(at),
      )
      return HttpResponse.json({ data: { events, next_cursor: null } })
    }),
  )
}

const ids = (store: TimelineStore) =>
  store.events.value.map((e) =>
    e.localEcho === undefined ? e.event_id : e.localEcho.status,
  )
const passGrace = () => vi.advanceTimersByTime(UNKNOWN_SEND_GRACE_MS)

describe('a send with an unknown outcome', () => {
  it.each([
    ['a 504', timedOut],
    ['a proxy error with no envelope', () => new Response('', { status: 502 })],
    ['a dropped connection', () => HttpResponse.error()],
  ])('is not called failed after %s', async (_, answer) => {
    serveSends(answer)
    const store = makeStore()

    expect(await store.send('hello', { senderId: ME })).toBe(false)

    expect(ids(store)).toEqual(['unknown'])
    // The row says it; a banner would outlive the event that settles it.
    expect(store.error.value).toBeNull()
  })

  it('is settled by its event, in place', async () => {
    serveSends(timedOut)
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    store.ingestLive(event('$other', 5, { body: 'reply', sender: '@bob:hs' }))

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$mine', '$other'])
    passGrace()
    expect(ids(store)).toEqual(['$mine', '$other'])
    expect(store.error.value).toBeNull()
  })

  it('reads as failed, with the reason, once the grace period passes', async () => {
    serveSends(timedOut)
    const store = makeStore()
    await store.send('hello', { senderId: ME })

    vi.advanceTimersByTime(UNKNOWN_SEND_GRACE_MS - 5_000)
    expect(ids(store)).toEqual(['unknown'])
    vi.advanceTimersByTime(5_000)

    expect(ids(store)).toEqual(['failed'])
    expect(store.events.value[0].localEcho?.unknownReason).toBe(
      'send timed out',
    )
  })

  it('is settled by an event later than the grace period', async () => {
    serveSends(timedOut)
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    passGrace()

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$mine'])
  })

  it('counts as sent when its event beat the answer', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(async () => {
      await gate
      return timedOut()
    })
    const store = makeStore()
    const sending = store.send('hello', { senderId: ME })
    store.ingestLive(event('$mine', 6))
    answer()

    expect(await sending).toBe(true)
    expect(ids(store)).toEqual(['$mine'])
    expect(store.error.value).toBeNull()
  })

  it('is settled by a head page when the live frame was missed', async () => {
    serveSends(timedOut)
    serveTimeline(event('$old', 1, { body: 'before' }))
    const store = makeStore()
    await store.loadLatest()
    await store.send('hello', { senderId: ME })

    serveTimeline(event('$mine', 6), event('$old', 1, { body: 'before' }))
    await store.loadLatest()

    expect(ids(store)).toEqual(['$old', '$mine'])
  })

  it('is not settled by an event from before it, or in another thread', async () => {
    serveSends(timedOut)
    serveTimeline(event('$same', 5))
    const store = makeStore()
    await store.loadLatest()
    await store.send('hello', { senderId: ME })

    await store.loadLatest()
    store.ingestLive(
      event('$threaded', 6, {
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      }),
    )

    expect(ids(store)).toContain('unknown')
  })

  const inReplyTo = (id: string) => ({ 'm.in_reply_to': { event_id: id } })
  const inThread = { rel_type: 'm.thread', event_id: '$root' }
  it.each([
    {
      kind: 'a reply',
      thread: undefined,
      replyTo: '$target',
      other: inReplyTo('$elsewhere'),
      own: inReplyTo('$target'),
    },
    {
      kind: 'a thread message',
      thread: '$root',
      replyTo: undefined,
      other: { ...inThread, ...inReplyTo('$target') },
      own: inThread,
    },
    {
      // What Matrix adds for clients without threads is not a reply.
      kind: 'a thread message with a reply fallback',
      thread: '$root',
      replyTo: undefined,
      other: { ...inThread, ...inReplyTo('$latest') },
      own: { ...inThread, is_falling_back: true, ...inReplyTo('$latest') },
    },
    {
      kind: 'a reply in a thread',
      thread: '$root',
      replyTo: '$target',
      other: inThread,
      own: { ...inThread, ...inReplyTo('$target') },
    },
  ])(
    'is settled only by its own event: $kind',
    async ({ thread, replyTo, other, own }) => {
      serveSends(timedOut)
      const store = makeStore(thread)
      await store.send('hello', { senderId: ME, replyTo })

      store.ingestLive(event('$other', 6, { relates_to: other }))
      expect(ids(store)).toEqual(['unknown', '$other'])

      store.ingestLive(event('$mine', 7, { relates_to: own }))
      expect(ids(store)).toEqual(['$mine', '$other'])
    },
  )

  it('yields to a pending send of the same text', async () => {
    serveSends(timedOut, () => new Promise<Response>(() => {}))
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    void store.send('hello', { senderId: ME })

    store.ingestLive(event('$second', 6))

    // The second send's event must not hide that the first may be missing.
    expect(ids(store)).toEqual(['unknown', '$second'])
    store.ingestLive(event('$first', 7))
    expect(ids(store)).toEqual(['$first', '$second'])
  })

  it('can be sent again or discarded while it waits', async () => {
    const calls = serveSends(timedOut, sent('$again'), timedOut)
    server.use(
      http.get(EVENTS_PATH, () =>
        HttpResponse.json({ data: event('$again', 6) }),
      ),
    )
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    expect(await store.retrySend(store.events.value[0].event_id)).toBe(true)
    expect(calls()).toBe(2)
    expect(ids(store)).toEqual(['$again'])

    await store.send('bye', { senderId: ME })
    store.discardSend(store.events.value[1].event_id)
    passGrace()
    expect(ids(store)).toEqual(['$again'])
  })

  it('is still settled by the first event after its retry was refused', async () => {
    serveSends(timedOut, refused)
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    await store.retrySend(store.events.value[0].event_id)
    expect(ids(store)).toEqual(['failed'])

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$mine'])
  })

  it('applies to stickers', async () => {
    server.use(http.post(`${ROOM_PATH}/send-sticker`, timedOut))
    const store = makeStore()
    const sticker = { body: 'hello', url: 'mxc://hs/cat' }
    await store.sendSticker(sticker, { senderId: ME })
    expect(ids(store)).toEqual(['unknown'])

    store.ingestLive(event('$mine', 6, { type: 'm.sticker', content: sticker }))
    expect(ids(store)).toEqual(['$mine'])
  })
})

describe('a definite failure', () => {
  it('stays failed when a matching event arrives', async () => {
    serveSends(refused)
    const store = makeStore()
    expect(await store.send('hello', { senderId: ME })).toBe(false)
    expect(ids(store)).toEqual(['failed'])
    expect(store.error.value).toBe('not allowed')

    store.ingestLive(event('$other-device', 6))

    expect(ids(store)).toEqual(['failed', '$other-device'])
  })
})

describe('an unknown outcome while parked in history', () => {
  const old = event('$old', 1, { body: 'before' })

  async function parked(): Promise<TimelineStore> {
    serveTimeline(old)
    const store = makeStore()
    await store.jumpTo(1)
    return store
  }

  it('is settled by a live event the slice cannot show', async () => {
    serveSends(timedOut)
    const store = await parked()
    await store.send('hello', { senderId: ME })

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$old'])
  })

  it('counts as sent when that event beat the answer', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(async () => {
      await gate
      return timedOut()
    })
    const store = await parked()
    const sending = store.send('hello', { senderId: ME })
    store.ingestLive(event('$mine', 6))
    // Kept until its own answer says where it goes.
    expect(ids(store)).toEqual(['$old', 'pending'])
    answer()

    expect(await sending).toBe(true)
    expect(ids(store)).toEqual(['$old'])
  })

  it('is settled by paging forward to its event', async () => {
    serveSends(timedOut)
    const store = await parked()
    await store.send('hello', { senderId: ME })

    serveTimeline(event('$mine', 6), old)
    await store.loadNewer()

    expect(ids(store)).toEqual(['$old', '$mine'])
  })
})
