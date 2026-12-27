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

/** Events are recent, as a send's own is: `event(id, n)` is `n` ms past this. */
const START = Date.now() - 1_000

function event(id: string, order: number, overrides: object = {}): EventDto {
  return {
    account_id: ACCOUNT,
    event_id: id,
    room_id: ROOM,
    sender: ME,
    origin_ts: START + order,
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
/** `gate` holds an answer back until `open` is called. */
function makeGate() {
  let open!: () => void
  const gate = new Promise<void>((resolve) => (open = resolve))
  return { gate, open }
}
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

  it('is settled by its event, below what came before that', async () => {
    serveSends(timedOut)
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    store.ingestLive(event('$other', 5, { body: 'reply', sender: '@bob:hs' }))

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$other', '$mine'])
    passGrace()
    expect(ids(store)).toEqual(['$other', '$mine'])
    expect(store.error.value).toBeNull()
  })

  it('is settled above the sends still waiting below it', async () => {
    serveSends(timedOut, () => new Promise<Response>(() => {}))
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    store.ingestLive(event('$other', 5, { body: 'reply', sender: '@bob:hs' }))
    void store.send('bye', { senderId: ME })

    store.ingestLive(event('$mine', 6))

    expect(ids(store)).toEqual(['$other', '$mine', 'pending'])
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
      expect(ids(store)).toEqual(['$other', '$mine'])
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
    expect(ids(store)).toEqual(['$second', '$first'])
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
    await store.jumpTo(START + 1)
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

  it('is settled by a second event, beside a pending send of the same text', async () => {
    serveSends(timedOut, () => new Promise<Response>(() => {}))
    const store = await parked()
    await store.send('hello', { senderId: ME })
    void store.send('hello', { senderId: ME })

    store.ingestLive(event('$one', 6))
    expect(ids(store)).toEqual(['$old', 'unknown', 'pending'])
    store.ingestLive(event('$two', 7))

    expect(ids(store)).toEqual(['$old', 'pending'])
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

describe('an event that belongs to one send', () => {
  const old = event('$old', 1, { body: 'before' })
  const serveEvent = (...known: EventDto[]) =>
    server.use(
      http.get(EVENTS_PATH, ({ params }) => {
        const found = known.find((e) => e.event_id === params.eventId)
        return found === undefined
          ? new HttpResponse(null, { status: 404 })
          : HttpResponse.json({ data: found })
      }),
    )

  it('does not settle another on a head re-read', async () => {
    const second = event('$second', 6)
    serveSends(timedOut, sent('$second'))
    serveEvent(second)
    serveTimeline(old)
    const store = makeStore()
    await store.loadLatest()
    await store.send('hello', { senderId: ME })
    await store.send('hello', { senderId: ME })
    expect(ids(store)).toEqual(['$old', 'unknown', '$second'])

    serveTimeline(second, old)
    await store.loadLatest()

    expect(ids(store)).toEqual(['$old', '$second', 'unknown'])
  })

  it('does not settle another after it settled its own live', async () => {
    serveSends(timedOut, () => new Promise<Response>(() => {}))
    serveTimeline(old)
    const store = makeStore()
    await store.loadLatest()
    await store.send('hello', { senderId: ME })
    // Its answer never comes, so only the match says whose event it is.
    void store.send('hello', { senderId: ME })
    store.ingestLive(event('$second', 6))

    serveTimeline(event('$second', 6), old)
    await store.loadLatest()

    expect(ids(store)).toEqual(['$old', '$second', 'unknown'])
  })

  it('does not settle another when a jump replays it', async () => {
    serveSends(timedOut, () => new Promise<Response>(() => {}))
    serveTimeline(old)
    const store = makeStore()
    await store.loadLatest()
    await store.send('hello', { senderId: ME })
    void store.send('hello', { senderId: ME })

    const jump = store.jumpTo(START + 1)
    store.ingestLive(event('$second', 6))
    await jump

    // Parked, the pending send keeps its place for its own answer.
    expect(ids(store)).toEqual(['$old', 'unknown', 'pending'])
  })

  it('does not settle another while its own send waits for it', async () => {
    serveSends(timedOut, sent('$second'))
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    // The answer named the event, but it could not be fetched yet.
    await store.send('hello', { senderId: ME })
    expect(ids(store)).toEqual(['unknown', 'pending'])

    store.ingestLive(event('$first', 5))
    expect(ids(store)).toEqual(['$first', 'pending'])
    store.ingestLive(event('$second', 6))
    expect(ids(store)).toEqual(['$first', '$second'])
  })

  it('does not settle another when its own send had no echo', async () => {
    serveSends(timedOut, sent('$shared'))
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    await store.send('hello', { senderId: ME, progress: async () => {} })

    store.ingestLive(event('$shared', 6))

    expect(ids(store)).toEqual(['unknown', '$shared'])
  })

  const toX = { 'm.in_reply_to': { event_id: '$x' } }
  const inThread = { rel_type: 'm.thread', event_id: '$root' }
  it.each([
    ['reply', { replyTo: '$x' }, toX],
    ['thread message', { threadRoot: '$root' }, inThread],
  ])(
    'is not taken by a pending plain send: a late %s',
    async (_, options, relates_to) => {
      let answer!: () => void
      const gate = new Promise<void>((resolve) => (answer = resolve))
      serveSends(timedOut, async () => {
        await gate
        return timedOut()
      })
      const store = makeStore()
      await store.send('hello', { senderId: ME, ...options })
      const plain = store.send('hello', { senderId: ME })

      store.ingestLive(event('$related', 6, { relates_to }))
      expect(ids(store)).toEqual(['$related', 'pending'])
      answer()

      expect(await plain).toBe(false)
      expect(ids(store)).toEqual(['$related', 'unknown'])
    },
  )

  it('is not one from long before the send', async () => {
    serveSends(timedOut)
    const DAY = 86_400_000
    const linked = event('$old', 1, { origin_ts: START - 2 * DAY, body: 'x' })
    serveTimeline(linked)
    const store = makeStore()
    // From a permalink, the store has seen nothing newer than its slice.
    await store.jumpTo(START - 2 * DAY)
    await store.send('hello', { senderId: ME })

    const yesterday = event('$yesterday', 5, { origin_ts: START - DAY })
    serveTimeline(yesterday, linked)
    await store.loadNewer()

    expect(ids(store)).toEqual(['$old', '$yesterday', 'unknown'])
  })

  it('may be from a first attempt made long before the retry', async () => {
    serveSends(timedOut, refused)
    const store = makeStore()
    const start = Date.now()
    const now = vi.spyOn(Date, 'now').mockReturnValue(start)
    try {
      await store.send('hello', { senderId: ME })
      now.mockReturnValue(start + 3_600_000)
      await store.retrySend(store.events.value[0].event_id)
    } finally {
      now.mockRestore()
    }
    store.ingestLive(event('$mine', 6, { origin_ts: start }))

    expect(ids(store)).toEqual(['$mine'])
  })
})

describe('a pending send that took the event of another', () => {
  /** An unknown send, then a pending one of the same text, answered by `go`. */
  async function resend(answer: () => Response, options: object = {}) {
    const { gate, open } = makeGate()
    serveSends(timedOut, async () => {
      await gate
      return answer()
    })
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    const second = store.send('hello', { senderId: ME, ...options })
    const go = () => {
      open()
      return second
    }
    return { store, go }
  }

  it('gives it back when the answer names its own', async () => {
    const { store, go } = await resend(sent('$b'))
    store.ingestLive(event('$a', 6))
    expect(ids(store)).toEqual(['unknown', '$a'])

    expect(await go()).toBe(true)
    // `$b` could not be fetched, so its row waits for the live frame.
    expect(ids(store)).toEqual(['$a', 'pending'])
    store.ingestLive(event('$b', 7))

    expect(ids(store)).toEqual(['$a', '$b'])
    passGrace()
    expect(ids(store)).toEqual(['$a', '$b'])
  })

  it('shows its own event at once when that can be fetched', async () => {
    const { store, go } = await resend(sent('$b'))
    server.use(
      http.get(EVENTS_PATH, () => HttpResponse.json({ data: event('$b', 7) })),
    )
    store.ingestLive(event('$a', 6))
    await go()
    store.ingestLive(event('$b', 7))

    expect(ids(store)).toEqual(['$a', '$b'])
  })

  it('leaves both sent when its own event settled the other', async () => {
    const { store, go } = await resend(sent('$b'))
    store.ingestLive(event('$a', 6))
    store.ingestLive(event('$b', 7))
    expect(ids(store)).toEqual(['$a', '$b'])

    await go()

    expect(ids(store)).toEqual(['$a', '$b'])
  })

  it('gives it back when it came in a page', async () => {
    const { store, go } = await resend(sent('$b'))
    const old = event('$old', 1, { body: 'before' })
    serveTimeline(event('$a', 6), old)
    await store.loadLatest()
    expect(ids(store)).toEqual(['$old', '$a', 'unknown'])

    await go()

    expect(ids(store)).toEqual(['$old', '$a', 'pending'])
  })

  it('gives it back when it came while parked and then in a page', async () => {
    const { store, go } = await resend(sent('$b'))
    const old = event('$old', 1, { body: 'before' })
    serveTimeline(old)
    await store.jumpTo(START + 1)
    store.ingestLive(event('$a', 6))
    expect(ids(store)).toEqual(['$old', 'unknown', 'pending'])
    serveTimeline(event('$a', 6), old)
    await store.jumpTo(START + 10)
    expect(ids(store)).toEqual(['$old', '$a', 'unknown'])

    await go()
    expect(ids(store)).toEqual(['$old', '$a', 'pending'])
    expect(store.events.value[2].localEcho?.arrived).toBeUndefined()
  })

  it('comes back above the sends made after it', async () => {
    const { store, go } = await resend(sent('$b'))
    await new Promise((resolve) => setTimeout(resolve, 5))
    void store.send('bye', { senderId: ME })
    store.ingestLive(event('$a', 6))
    await go()

    expect(store.events.value.map((e) => e.body)).toEqual([
      'hello',
      'hello',
      'bye',
    ])
    expect(ids(store)[0]).toBe('$a')
  })

  it('comes back as failed when it is refused', async () => {
    const { store, go } = await resend(refused)
    store.ingestLive(event('$a', 6))

    expect(await go()).toBe(false)

    expect(ids(store)).toEqual(['$a', 'failed'])
    expect(store.error.value).toBe('not allowed')
    // The refused one can still be sent again.
    expect(store.events.value[1].localEcho?.body).toBe('hello')
  })

  it('gives it back when its trust refusal is handled elsewhere', async () => {
    const onTrustFailure = vi.fn()
    const untrusted = () =>
      HttpResponse.json(
        { error: { code: 'cross_signing_not_set_up', message: 'untrusted' } },
        { status: 409 },
      )
    const { store, go } = await resend(untrusted, { onTrustFailure })
    store.ingestLive(event('$a', 6))

    expect(await go()).toBe(false)

    expect(onTrustFailure).toHaveBeenCalledOnce()
    expect(ids(store)).toEqual(['$a'])
  })

  it('keeps it when no answer says otherwise', async () => {
    const { store, go } = await resend(timedOut)
    store.ingestLive(event('$a', 6))

    expect(await go()).toBe(true)
    expect(ids(store)).toEqual(['unknown', '$a'])
    store.ingestLive(event('$b', 7))
    expect(ids(store)).toEqual(['$a', '$b'])
  })

  it('trades with a third send that took its own', async () => {
    const second = makeGate()
    const third = makeGate()
    serveSends(
      timedOut,
      async () => {
        await second.gate
        return sent('$b')()
      },
      async () => {
        await third.gate
        return sent('$c')()
      },
    )
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    const b = store.send('hello', { senderId: ME })
    const c = store.send('hello', { senderId: ME })
    store.ingestLive(event('$a', 6))
    store.ingestLive(event('$b', 7))
    expect(ids(store)).toEqual(['unknown', '$a', '$b'])

    second.open()
    await b
    third.open()
    await c
    store.ingestLive(event('$c', 8))

    expect(ids(store)).toEqual(['$a', '$b', '$c'])
  })
})

describe('a device clock that runs fast', () => {
  const HOUR = 3_600_000
  /** The homeserver stamps the event an hour before this device's clock. */
  const late = (id: string, order: number, overrides: object = {}) =>
    event(id, order, { origin_ts: START - HOUR + order, ...overrides })

  it('still lets a live event take the place of its pending send', async () => {
    serveSends(() => new Promise<Response>(() => {}))
    const store = makeStore()
    void store.send('one', { senderId: ME })
    void store.send('two', { senderId: ME })

    store.ingestLive(late('$one', 6, { body: 'one' }))

    expect(ids(store)).toEqual(['$one', 'pending'])
  })

  it('keeps its place above messages that came before its event', async () => {
    serveSends(() => new Promise<Response>(() => {}))
    const store = makeStore()
    void store.send('one', { senderId: ME })
    void store.send('two', { senderId: ME })
    store.ingestLive(late('$other', 5, { body: 'hi', sender: '@bob:hs' }))

    store.ingestLive(late('$one', 6, { body: 'one' }))

    expect(ids(store)).toEqual(['$one', 'pending', '$other'])
  })

  it('does not settle an unknown send with an old live message', async () => {
    serveSends(timedOut)
    const store = makeStore()
    await store.send('hello', { senderId: ME })

    store.ingestLive(late('$old', 6))

    expect(ids(store)).toEqual(['unknown', '$old'])
  })

  it('does not count an old message as the send whose answer was lost', async () => {
    const { gate, open } = makeGate()
    serveSends(async () => {
      await gate
      return timedOut()
    })
    const store = makeStore()
    const sending = store.send('hello', { senderId: ME })
    // Catching up can bring an old message through the live stream.
    store.ingestLive(late('$old', 6))
    open()

    expect(await sending).toBe(false)
    expect(ids(store)).toEqual(['$old', 'unknown'])
  })
})

describe('a date jump during a send', () => {
  const old = event('$old', 1, { body: 'before' })

  it('keeps a pending send, and its unknown outcome', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(async () => {
      await gate
      return timedOut()
    })
    serveTimeline(old)
    const store = makeStore()
    const sending = store.send('hello', { senderId: ME })
    await store.jumpToDate(START, START + 10)
    expect(ids(store)).toEqual(['$old', 'pending'])
    answer()

    expect(await sending).toBe(false)
    expect(ids(store)).toEqual(['$old', 'unknown'])
  })

  it('keeps an unknown send', async () => {
    serveSends(timedOut)
    serveTimeline(old)
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    await store.jumpToDate(START, START + 10)

    expect(ids(store)).toEqual(['$old', 'unknown'])
  })
})

describe('a refused retry', () => {
  it('counts as sent when the first event replaced it', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(timedOut, async () => {
      await gate
      return refused()
    })
    const store = makeStore()
    await store.send('hello', { senderId: ME })
    const retry = store.retrySend(store.events.value[0].event_id)
    store.ingestLive(event('$mine', 6))
    answer()

    expect(await retry).toBe(true)
    expect(ids(store)).toEqual(['$mine'])
    expect(store.error.value).toBeNull()
  })

  it('counts as sent when the first event came while parked', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(timedOut, async () => {
      await gate
      return refused()
    })
    serveTimeline(event('$old', 1, { body: 'before' }))
    const store = makeStore()
    await store.jumpTo(START + 1)
    await store.send('hello', { senderId: ME })
    const retry = store.retrySend(store.events.value[1].event_id)
    store.ingestLive(event('$mine', 6))
    answer()

    expect(await retry).toBe(true)
    expect(ids(store)).toEqual(['$old'])
    expect(store.error.value).toBeNull()
  })

  it('gives a parked event it did not make to the send that did', async () => {
    let answer!: () => void
    const gate = new Promise<void>((resolve) => (answer = resolve))
    serveSends(timedOut, async () => {
      await gate
      return refused()
    })
    serveTimeline(event('$old', 1, { body: 'before' }))
    const store = makeStore()
    await store.jumpTo(START + 1)
    await store.send('hello', { senderId: ME })
    // Not a retry: a second send of the same text, which claims the event.
    const second = store.send('hello', { senderId: ME })
    store.ingestLive(event('$mine', 6))
    expect(ids(store)).toEqual(['$old', 'unknown', 'pending'])
    answer()

    expect(await second).toBe(false)
    expect(ids(store)).toEqual(['$old', 'failed'])
    expect(store.error.value).toBe('not allowed')
  })
})
