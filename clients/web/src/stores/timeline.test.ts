import { HttpResponse, http } from 'msw'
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
import { createApiClient } from '../api/client'
import { createMediaService } from '../media/media-service'
import { setPerfEnabled } from '../perf'
import { createTimelineStore, inReplyToId, type EventDto } from './timeline'

const BASE_URL = 'http://axon.test'
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const ROOM = '!room:hs'

// `relates_to` and `content` are free-form objects in the contract
// (generated as `Record<string, never>`), so overrides take them loosely
// and cast.
function event(
  id: string,
  ts: number,
  overrides: Partial<Omit<EventDto, 'relates_to' | 'content'>> & {
    relates_to?: unknown
    content?: unknown
  } = {},
): EventDto {
  return {
    account_id: ACCOUNT,
    event_id: id,
    room_id: ROOM,
    sender: '@alice:hs',
    origin_ts: ts,
    arrival_order: ts,
    type: 'm.room.message',
    body: `body of ${id}`,
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  } as EventDto
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

function makeStore(threadRoot?: string) {
  const auth = {
    getToken: () => 'tok-test',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const api = createApiClient(auth, BASE_URL)
  const media = createMediaService({ auth, baseUrl: BASE_URL })
  return createTimelineStore(api, media, ACCOUNT, ROOM, threadRoot)
}

const TIMELINE_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/timeline`
const SEND_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(ROOM)}/send`
const EVENT_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`

describe('createTimelineStore', () => {
  it('keeps imported portal messages after setup across live frames and forward paging', async () => {
    const portal_history = { created_ts: 1000, bridge_ts: 1300 }
    const setup = event('$setup', 1100, { type: 'm.bridge' })
    const first = event('$imported', 100)
    const newer = event('$current', 2000)
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const params = new URL(request.url).searchParams
        expect(params.get('display_order')).toBe('true')
        const after = params.get('after_event_id')
        const events =
          after === '$current'
            ? []
            : after === '$setup'
              ? [newer, first]
              : params.get('at_ts') === '1200'
                ? [setup]
                : [newer, first, setup]
        return HttpResponse.json({
          data: { events, next_cursor: null, portal_history },
        })
      }),
    )
    const store = makeStore()
    const ids = () => store.events.value.map((row) => row.event_id)
    await store.loadLatest()
    expect(ids()).toEqual(['$setup', '$imported', '$current'])
    store.ingestLive(event('$late-import', 120))
    expect(ids()).toEqual(['$setup', '$imported', '$late-import', '$current'])

    await store.jumpTo(1200)
    expect(ids()).toEqual(['$setup'])
    await store.loadNewer()
    expect(ids()).toEqual(['$setup', '$imported', '$current'])
    await store.loadNewer()
    expect(store.atEnd.value).toBe(true)
  })

  it.each(['pending', 'failed'] as const)(
    'keeps a %s echo after the current message when an import arrives',
    async (status) => {
      let finishSend!: () => void
      const sendGate = new Promise<void>((resolve) => {
        finishSend = resolve
      })
      server.use(
        http.get(TIMELINE_PATH, () =>
          HttpResponse.json({
            data: {
              events: [
                event('$current', 2000),
                event('$imported', 100),
                event('$setup', 1100),
              ],
              next_cursor: null,
              portal_history: { created_ts: 1000, bridge_ts: 1300 },
            },
          }),
        ),
        http.post(SEND_PATH, async () => {
          await sendGate
          return status === 'failed'
            ? HttpResponse.json(
                { error: { code: 'forbidden', message: 'nope' } },
                { status: 403 },
              )
            : HttpResponse.json({ data: { event_id: '$mine' } })
        }),
        http.get(EVENT_PATH, () =>
          HttpResponse.json({
            data: event('$mine', 3000, { body: 'new send' }),
          }),
        ),
      )
      const store = makeStore()
      await store.loadLatest()
      const sending = store.send('new send', { senderId: '@alice:hs' })
      try {
        if (status === 'failed') {
          finishSend()
          await sending
        }
        expect(store.events.value.at(-1)?.localEcho?.status).toBe(status)
        const echoId = store.events.value.at(-1)?.event_id
        store.ingestLive(event('$late-import', 120))
        expect(store.events.value.map((row) => row.event_id)).toEqual([
          '$setup',
          '$imported',
          '$late-import',
          '$current',
          echoId,
        ])
      } finally {
        finishSend()
        await sending
      }
      if (status === 'pending') {
        expect(store.events.value.map((row) => row.event_id)).toEqual([
          '$setup',
          '$imported',
          '$late-import',
          '$current',
          '$mine',
        ])
      }
    },
  )

  it('re-anchors a timestamp slice if a forward probe discovers a portal boundary', async () => {
    let discovered = false
    const requests: string[] = []
    const setup = event('$setup', 1000)
    const imported = event('$imported', 100)
    const current = event('$current', 2000)
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const query = new URL(request.url).searchParams
        const at = query.get('at_ts')
        const after = query.get('after_event_id')
        requests.push(after ?? at ?? 'head')
        return HttpResponse.json({
          data: {
            events:
              after === '$setup'
                ? [current, imported]
                : discovered && at !== '1000'
                  ? [current]
                  : [setup],
            next_cursor: null,
            ...(discovered && {
              portal_history: { created_ts: 1000, bridge_ts: 1300 },
            }),
          },
        })
      }),
    )
    const store = makeStore()
    await store.jumpTo(1000)
    discovered = true
    await store.loadNewer()
    expect(requests).toHaveLength(3)
    expect(requests.at(-1)).toBe('1000')
    expect(store.events.value.map((row) => row.event_id)).toEqual(['$setup'])
    await store.loadNewer()
    expect(requests.at(-1)).toBe('$setup')
    expect(store.events.value.map((row) => row.event_id)).toEqual([
      '$setup',
      '$imported',
      '$current',
    ])
  })

  it('loads the newest page into ascending display order', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: {
            // Server order: newest first.
            events: [event('$3', 300), event('$2', 200), event('$1', 100)],
            next_cursor: 'c1',
          },
        }),
      ),
    )

    const store = makeStore()
    await store.loadLatest()

    expect(store.loading.value).toBe(false)
    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$1',
      '$2',
      '$3',
    ])
    expect(store.atStart.value).toBe(false)
  })

  /// The head load reports its own outcome, because no signal it leaves behind
  /// distinguishes the three cases: `error` is store-wide (sends, redactions and
  /// the re-decryption retry write it too) and the parked-slice no-op touches
  /// nothing at all. Consumers gate read-state claims on this (ADR 0089/#136).
  describe('loadLatest reports what the head load did', () => {
    it('reports applied when it replaces an empty slice', async () => {
      server.use(
        http.get(TIMELINE_PATH, () =>
          HttpResponse.json({
            data: { events: [event('$1', 100)], next_cursor: null },
          }),
        ),
      )
      const store = makeStore()

      expect(await store.loadLatest()).toBe('applied')
      expect(store.atEnd.value).toBe(true)
    })

    it('reports failed when the fetch fails', async () => {
      server.use(
        http.get(TIMELINE_PATH, () => new HttpResponse(null, { status: 500 })),
      )
      const store = makeStore()

      expect(await store.loadLatest()).toBe('failed')
    })

    it('reports declined when it will not move a slice parked in history', async () => {
      server.use(
        http.get(TIMELINE_PATH, ({ request }) => {
          const atTs = new URL(request.url).searchParams.get('at_ts')
          return HttpResponse.json({
            data:
              atTs === null
                ? { events: [event('$head', 900)], next_cursor: 'c1' }
                : { events: [event('$old', 100)], next_cursor: 'c2' },
          })
        }),
      )
      const store = makeStore()
      await store.jumpTo(100)
      expect(store.atEnd.value).toBe(false)

      // The head shares nothing with the parked page, so `refreshHead` bails by
      // design (WCR-05) — and says so, rather than looking like a success.
      expect(await store.loadLatest()).toBe('declined')
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$old'])
      expect(store.error.value).toBeNull()
    })

    it('reports applied when the head merges into an overlapping slice', async () => {
      server.use(
        http.get(TIMELINE_PATH, () =>
          HttpResponse.json({
            data: { events: [event('$1', 100)], next_cursor: 'c1' },
          }),
        ),
      )
      const store = makeStore()
      await store.loadLatest()

      expect(await store.loadLatest()).toBe('applied')
    })

    /// Losing a generation race is not a failure: the winner may have applied a
    /// perfectly good head. A caller that reads this as "couldn't verify" would
    /// strand whatever it was gating on (PR review on #136).
    it('reports superseded when a sibling load wins the race', async () => {
      let releaseFirst!: () => void
      const firstGate = new Promise<void>((resolve) => {
        releaseFirst = resolve
      })
      let calls = 0
      server.use(
        http.get(TIMELINE_PATH, async () => {
          calls += 1
          if (calls === 1) {
            await firstGate
            return HttpResponse.json({
              data: { events: [event('$stale', 100)], next_cursor: null },
            })
          }
          return HttpResponse.json({
            data: { events: [event('$fresh', 200)], next_cursor: null },
          })
        }),
      )
      const store = makeStore()

      const first = store.loadLatest() // stalled
      expect(await store.loadLatest()).toBe('applied') // supersedes it
      releaseFirst()

      expect(await first).toBe('superseded')
      // And the store is holding the winner's head, not nothing — which is why
      // the loser must not be treated as a failure.
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$fresh'])
    })

    /// The room-open readout reports each head load's outcome, because
    /// `timeline:fetch:end` only says the request came back — not whether its
    /// page was applied or thrown away.
    it('marks what each head load did, for the room-open readout', async () => {
      server.use(
        http.get(TIMELINE_PATH, () =>
          HttpResponse.json({
            data: { events: [event('$1', 100)], next_cursor: null },
          }),
        ),
      )
      performance.clearMarks()
      setPerfEnabled(true)
      try {
        const store = makeStore()
        expect(await store.loadLatest()).toBe('applied')

        const marks = performance.getEntriesByName(
          'axon:timeline:head:settled',
        ) as PerformanceMark[]
        // `startedAt` lets the readout drop a settle from an abandoned open.
        expect(marks.map((mark) => mark.detail)).toEqual([
          {
            roomId: ROOM,
            thread: false,
            outcome: 'applied',
            startedAt: expect.any(Number),
            // A cold load replaces the slice; there was no gap to measure.
            added: null,
            replaced: false,
          },
        ])
      } finally {
        setPerfEnabled(false)
        performance.clearMarks()
      }
    })
  })

  /**
   * Two head loads for the same room ask for the same thing, so whichever lands
   * first paints. Waiting only for the *newest* one let a request stalled on a
   * cell link hold "Loading messages…" up indefinitely over a page that had
   * already arrived — the room open that stuck on an iPhone until the user
   * backed out and re-entered.
   */
  describe('concurrent head loads', () => {
    const page = (events: EventDto[]) =>
      HttpResponse.json({ data: { events, next_cursor: null } })

    it('leaves the placeholder to the next head when recovery is canceled', async () => {
      server.use(http.get(TIMELINE_PATH, () => page([event('$live', 200)])))
      const store = makeStore()
      // A frame before the initial GET sends the recovery through refreshHead.
      store.ingestLive(event('$live', 200))
      const controller = new AbortController()
      const load = store.loadLatest({
        reason: 'resume',
        signal: controller.signal,
      })
      controller.abort()
      expect(await load).toBe('superseded')
      expect(store.loading.value).toBe(true)
      expect(store.error.value).toBeNull()

      expect(await store.loadLatest()).toBe('applied')
      expect(store.loading.value).toBe(false)
    })

    it('ignores a warm pre-resume page that arrives after the repaired timeline', async () => {
      let release!: () => void
      const gate = new Promise<void>((resolve) => {
        release = resolve
      })
      let reads = 0
      server.use(
        http.get(TIMELINE_PATH, async () => {
          if (++reads === 1) {
            await gate
            return page([event('$old', 100)])
          }
          return page([event('$new', 200), event('$old', 100)])
        }),
      )
      const store = makeStore()
      store.ingestLive(event('$old', 100))
      const stale = store.loadLatest()
      await store.loadLatest({
        reason: 'resume',
        signal: new AbortController().signal,
      })
      release()
      expect(await stale).toBe('superseded')
      expect(store.loading.value).toBe(false)
      expect(store.events.value.map((row) => row.event_id)).toEqual([
        '$old',
        '$new',
      ])
    })

    it('refreshes the head after racing a failed jump on a warm slice', async () => {
      server.use(
        http.get(TIMELINE_PATH, ({ request }) =>
          new URL(request.url).searchParams.has('at_ts')
            ? new HttpResponse(null, { status: 503 })
            : page([event('$new', 300), event('$old', 100)]),
        ),
      )
      const store = makeStore()
      store.ingestLive(event('$old', 100))
      const jump = store.jumpTo(200)
      const recovery = store.loadLatest({
        reason: 'resume',
        signal: new AbortController().signal,
      })
      expect(await jump).toBe('failed')
      expect(await recovery).toBe('applied')
      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$old',
        '$new',
      ])
    })

    it.each(['cancel', 'navigate'])(
      'drops a deferred refresh after a failed date jump if we %s',
      async (action) => {
        let heads = 0
        server.use(
          http.get(TIMELINE_PATH, ({ request }) => {
            const ts = new URL(request.url).searchParams.get('at_ts')
            if (ts === '200') return new HttpResponse(null, { status: 503 })
            if (ts === null) heads += 1
            return page([event('$new', 300)])
          }),
        )
        const store = makeStore()
        const controller = new AbortController()
        const jump = store.jumpToDate(100, 200)
        const recovery = store.loadLatest({
          reason: 'resume',
          signal: controller.signal,
        })
        if (action === 'cancel') controller.abort()
        else await store.jumpTo(300)
        await jump
        expect(await recovery).toBe('superseded')
        expect(heads).toBe(0)
      },
    )

    it('keeps a cold notification jump in charge when a reconnect races it', async () => {
      server.use(
        http.get(TIMELINE_PATH, ({ request }) =>
          page([
            new URL(request.url).searchParams.has('at_ts')
              ? event('$target', 100)
              : event('$new', 900),
          ]),
        ),
      )
      const store = makeStore()
      const signal = new AbortController().signal
      const jump = store.jumpTo(100, { reason: 'notification', signal })
      await store.loadLatest({ reason: 'reconnect', signal })
      expect(await jump).toBe('applied')
      expect(store.events.value[0].event_id).toBe('$target')
    })

    it('keeps unsent work through a notification jump', async () => {
      server.use(
        http.get(TIMELINE_PATH, () => page([event('$target', 100)])),
        http.post(SEND_PATH, () =>
          HttpResponse.json(
            { error: { code: 'forbidden', message: 'nope' } },
            { status: 403 },
          ),
        ),
      )
      const store = makeStore()
      await store.send('unsent', { senderId: '@alice:hs' })
      await store.jumpTo(100, {
        reason: 'notification',
        signal: new AbortController().signal,
      })
      expect(store.events.value.at(-1)?.localEcho?.status).toBe('failed')
    })

    it('paints the earlier head load when a later sibling stalls', async () => {
      let calls = 0
      server.use(
        http.get(TIMELINE_PATH, async () => {
          calls += 1
          if (calls > 1) {
            await new Promise(() => {})
          }
          return page([event('$1', 100)])
        }),
      )
      const store = makeStore()

      const first = store.loadLatest()
      void store.loadLatest() // stalls, and never settles

      expect(await first).toBe('applied')
      expect(calls).toBe(2)
      expect(store.loading.value).toBe(false)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
    })

    it('still shows live events while a later sibling stalls forever', async () => {
      // The companion to the test above, and the assertion it was missing. A
      // sibling head load that never settles is a real, documented scenario
      // (the room open that stuck on an iPhone). A design that held live
      // frames until *every* load in flight settled would hold them for the
      // store's lifetime here — the timeline looking fully loaded, `loading`
      // false, and every new message silently withheld (review on #465).
      let calls = 0
      server.use(
        http.get(TIMELINE_PATH, async () => {
          calls += 1
          if (calls > 1) {
            await new Promise(() => {})
          }
          return page([event('$1', 100)])
        }),
      )
      const store = makeStore()

      const first = store.loadLatest()
      void store.loadLatest() // stalls, and never settles
      expect(await first).toBe('applied')

      store.ingestLive(event('$live', 200))

      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1', '$live'])
    })

    it('folds a later sibling into the page an earlier one painted', async () => {
      let releaseSecond!: () => void
      const secondGate = new Promise<void>((resolve) => {
        releaseSecond = resolve
      })
      let calls = 0
      server.use(
        http.get(TIMELINE_PATH, async () => {
          calls += 1
          if (calls === 1) {
            return page([event('$1', 100)])
          }
          await secondGate
          return page([event('$2', 200), event('$1', 100)])
        }),
      )
      const store = makeStore()

      const first = store.loadLatest()
      const second = store.loadLatest()
      expect(await first).toBe('applied')
      releaseSecond()

      expect(await second).toBe('applied')
      expect(store.loading.value).toBe(false)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1', '$2'])
    })

    it.each([false, true])(
      'clears loading when a gap-fill paints over a live frame before the first page (resume %s)',
      async (resume) => {
        let releaseFirst!: () => void
        const firstGate = new Promise<void>((resolve) => {
          releaseFirst = resolve
        })
        let calls = 0
        server.use(
          http.get(TIMELINE_PATH, async () => {
            calls += 1
            if (calls === 1) {
              await firstGate
            }
            return page([event('$live', 200), event('$1', 100)])
          }),
        )
        const store = makeStore()

        const first = store.loadLatest() // stalled
        // A frame reaches the empty slice, so the reconnect gap-fill that follows
        // takes `refreshHead`'s path rather than `replaceSlice`'s.
        store.ingestLive(event('$live', 200))
        expect(
          await store.loadLatest(
            resume
              ? { reason: 'resume', signal: new AbortController().signal }
              : undefined,
          ),
        ).toBe('applied')
        expect(store.loading.value).toBe(false)

        releaseFirst()
        expect(await first).toBe('superseded')
        expect(store.loading.value).toBe(false)
        expect(store.events.value.map((e) => e.event_id)).toEqual([
          '$1',
          '$live',
        ])
      },
    )

    it('does not let a head load unveil the pane under a jump still in flight', async () => {
      let releaseHead!: () => void
      const headGate = new Promise<void>((resolve) => {
        releaseHead = resolve
      })
      let releaseJump!: () => void
      const jumpGate = new Promise<void>((resolve) => {
        releaseJump = resolve
      })
      server.use(
        http.get(TIMELINE_PATH, async ({ request }) => {
          if (new URL(request.url).searchParams.get('at_ts') === null) {
            await headGate
            return page([event('$head', 900)])
          }
          await jumpGate
          return page([event('$old', 100)])
        }),
      )
      const store = makeStore()

      const head = store.loadLatest()
      const jump = store.jumpTo(100)
      releaseHead()

      expect(await head).toBe('superseded')
      expect(store.loading.value).toBe(true)
      releaseJump()
      await jump
      expect(store.loading.value).toBe(false)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$old'])
    })

    /**
     * The warm re-entry path (ADR 0085): a store kept only because it holds an
     * unsent send, left while a jump was still in flight, is resumed at the head
     * on re-entry. That jump raised `loading` and will never apply, so the head
     * load that follows must be the one to clear it (PR #389 review).
     */
    describe('after resumeAtHead over a jump still in flight', () => {
      function setUp(head: () => Response | Promise<Response>) {
        let releaseJump!: () => void
        const jumpGate = new Promise<void>((resolve) => {
          releaseJump = resolve
        })
        let heads = 0
        server.use(
          http.get(TIMELINE_PATH, async ({ request }) => {
            if (new URL(request.url).searchParams.get('at_ts') !== null) {
              await jumpGate
              return page([event('$old', 100)])
            }
            heads += 1
            return heads === 1 ? page([event('$head', 900)]) : head()
          }),
          http.post(SEND_PATH, () =>
            HttpResponse.json(
              { error: { code: 'forbidden', message: 'nope' } },
              { status: 403 },
            ),
          ),
        )
        return { releaseJump }
      }

      async function parkedWithUnsentWork() {
        const store = makeStore()
        await store.loadLatest()
        await store.send('draft', { senderId: '@alice:hs' })
        const jump = store.jumpTo(100)
        expect(store.loading.value).toBe(true)
        // What `TimelineStoreCache.acquire` does for a parked store it keeps.
        store.resumeAtHead()
        return { store, jump }
      }

      it('clears loading once the head paints', async () => {
        const { releaseJump } = setUp(() => page([event('$head', 900)]))
        const { store, jump } = await parkedWithUnsentWork()

        expect(await store.loadLatest()).toBe('applied')
        expect(store.loading.value).toBe(false)
        expect(store.events.value[0].event_id).toBe('$head')
        expect(store.events.value.at(-1)?.localEcho?.status).toBe('failed')

        // The discarded jump landing late changes nothing.
        releaseJump()
        await jump
        expect(store.loading.value).toBe(false)
        expect(store.events.value[0].event_id).toBe('$head')
      })

      it('clears loading when the head load fails, keeping the unsent send', async () => {
        setUp(() => HttpResponse.json({}, { status: 503 }))
        const { store } = await parkedWithUnsentWork()

        expect(await store.loadLatest()).toBe('failed')
        expect(store.loading.value).toBe(false)
        expect(store.events.value.at(-1)?.localEcho?.status).toBe('failed')
      })
    })
  })

  it('loadOlder prepends and flags the room start', async () => {
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const cursor = new URL(request.url).searchParams.get('cursor')
        if (cursor === null) {
          return HttpResponse.json({
            data: { events: [event('$3', 300)], next_cursor: 'c1' },
          })
        }
        expect(cursor).toBe('c1')
        return HttpResponse.json({
          data: {
            events: [event('$2', 200), event('$1', 100)],
            next_cursor: null,
          },
        })
      }),
    )

    const store = makeStore()
    await store.loadLatest()
    await store.loadOlder()

    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$1',
      '$2',
      '$3',
    ])
    expect(store.atStart.value).toBe(true)

    // At the start there is nothing further to fetch — no request happens.
    await store.loadOlder()
    expect(store.events.value).toHaveLength(3)
  })

  it('discards an in-flight older page when the slice is replaced (WCR-03)', async () => {
    let releaseOlder!: () => void
    const olderGate = new Promise<void>((resolve) => {
      releaseOlder = resolve
    })
    let headCalls = 0
    server.use(
      http.get(TIMELINE_PATH, async ({ request }) => {
        const cursor = new URL(request.url).searchParams.get('cursor')
        if (cursor === 'c1') {
          // The scroll-back page, stalled until after the gap-fill lands.
          await olderGate
          return HttpResponse.json({
            data: {
              events: [event('$2', 200), event('$1', 100)],
              next_cursor: 'c0',
            },
          })
        }
        headCalls += 1
        return HttpResponse.json({
          data:
            headCalls === 1
              ? { events: [event('$3', 300)], next_cursor: 'c1' }
              : { events: [event('$9', 900)], next_cursor: 'c8' },
        })
      }),
    )

    const store = makeStore()
    await store.loadLatest()
    const older = store.loadOlder() // in flight against cursor c1
    await store.loadLatest() // reconnect gap-fill replaces the slice
    releaseOlder()
    await older

    // The stale page fetched against the old cursor must not splice into the
    // replaced slice, and the cursor must stay the new head's.
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$9'])
    expect(store.loadingOlder.value).toBe(false)
    expect(store.atStart.value).toBe(false)
  })

  it('of two racing slice replacements, the newer request wins (WCR-03)', async () => {
    let releaseFirst!: () => void
    const firstGate = new Promise<void>((resolve) => {
      releaseFirst = resolve
    })
    let calls = 0
    server.use(
      http.get(TIMELINE_PATH, async () => {
        calls += 1
        if (calls === 1) {
          await firstGate
          return HttpResponse.json({
            data: { events: [event('$stale', 100)], next_cursor: null },
          })
        }
        return HttpResponse.json({
          data: { events: [event('$fresh', 200)], next_cursor: null },
        })
      }),
    )

    const store = makeStore()
    const first = store.loadLatest() // stalled
    await store.loadLatest() // completes first
    releaseFirst()
    await first

    // The older request's late response must not clobber the newer slice.
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$fresh'])
  })

  it('jumpTo passes at_ts and replaces the slice', async () => {
    let seenAtTs: string | null = null
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        seenAtTs = new URL(request.url).searchParams.get('at_ts')
        if (seenAtTs === null) {
          return HttpResponse.json({
            data: { events: [event('$9', 900)], next_cursor: 'c9' },
          })
        }
        return HttpResponse.json({
          data: {
            events: [event('$2', 200), event('$1', 100)],
            next_cursor: null,
          },
        })
      }),
    )

    const store = makeStore()
    await store.loadLatest()
    await store.jumpTo(250)

    expect(seenAtTs).toBe('250')
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1', '$2'])
  })

  it('jumpToDate walks older pages until the page reaches the day start', async () => {
    const requests: string[] = []
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const params = new URL(request.url).searchParams
        requests.push(params.toString())
        if (params.get('at_ts') === '1000') {
          return HttpResponse.json({
            data: {
              events: [event('$late2', 900), event('$late1', 800)],
              next_cursor: 'older',
            },
          })
        }
        if (params.get('cursor') === 'older') {
          return HttpResponse.json({
            data: {
              events: [event('$early', 150), event('$before', 90)],
              next_cursor: 'before',
            },
          })
        }
        return HttpResponse.json({
          data: { events: [], next_cursor: null },
        })
      }),
    )

    const store = makeStore()
    await store.jumpToDate(100, 1000)

    expect(requests).toEqual([
      'limit=50&at_ts=1000&display_order=true',
      'limit=50&cursor=older&display_order=true',
    ])
    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$before',
      '$early',
    ])
    expect(store.atEnd.value).toBe(false)
    expect(store.atStart.value).toBe(false)
  })

  it('jumpToDate does not stop on hidden thread members in the room timeline', async () => {
    const requests: string[] = []
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const params = new URL(request.url).searchParams
        requests.push(params.toString())
        if (params.get('at_ts') === '1000') {
          return HttpResponse.json({
            data: {
              events: [
                event('$visible-late', 800),
                event('$hidden-thread-on-day', 90, {
                  relates_to: { rel_type: 'm.thread', event_id: '$root' },
                }),
              ],
              next_cursor: 'older',
            },
          })
        }
        if (params.get('cursor') === 'older') {
          return HttpResponse.json({
            data: {
              events: [event('$visible-on-day', 150), event('$before-day', 90)],
              next_cursor: 'before',
            },
          })
        }
        return HttpResponse.json({
          data: { events: [], next_cursor: null },
        })
      }),
    )

    const store = makeStore()
    await store.jumpToDate(100, 1000)

    expect(requests).toEqual([
      'limit=50&at_ts=1000&display_order=true',
      'limit=50&cursor=older&display_order=true',
    ])
    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$before-day',
      '$visible-on-day',
    ])
  })

  describe('forward paging after a jump (loadNewer)', () => {
    /**
     * A timeline handler with the real endpoint's paging semantics: pages are
     * newest-first, `at_ts` bounds them from above, `limit` sizes them. Good
     * enough for `loadNewer`'s probes; `cursor` is not modeled (the probes
     * never send one).
     */
    function pagedTimeline(all: ReturnType<typeof event>[]) {
      return http.get(TIMELINE_PATH, ({ request }) => {
        const params = new URL(request.url).searchParams
        const limit = Number(params.get('limit') ?? 50)
        const atTs = params.get('at_ts')
        let pool = [...all].sort((a, b) => b.origin_ts - a.origin_ts)
        if (atTs !== null) {
          pool = pool.filter((e) => e.origin_ts <= Number(atTs))
        }
        return HttpResponse.json({
          data: { events: pool.slice(0, limit), next_cursor: null },
        })
      })
    }

    it('keeps a send report when its live frame arrives outside the slice', async () => {
      const report = { device_count: 3, user_count: 2 }
      const sent = event('$sent', 200, { body: 'hello' })
      server.use(
        pagedTimeline([event('$old', 100), sent]),
        http.post(SEND_PATH, () =>
          HttpResponse.json({
            data: { event_id: sent.event_id, room_key_withheld: report },
          }),
        ),
        http.get(EVENT_PATH, () => new HttpResponse(null, { status: 404 })),
      )
      const store = makeStore()
      await store.jumpTo(100)
      expect(store.atEnd.value).toBe(false)
      await store.send('hello', { senderId: '@alice:hs' })
      store.ingestLive(sent)
      expect(
        store.events.value.some((row) => row.event_id === sent.event_id),
      ).toBe(false)

      await store.loadNewer()
      const loaded = store.events.value.find(
        (row) => row.event_id === sent.event_id,
      )
      expect(loaded?.room_key_withheld).toEqual(report)
    })

    it('jumpTo clears atEnd; loadNewer appends the contiguous newer run', async () => {
      const all = [event('$1', 100), event('$2', 200), event('$3', 300)]
      server.use(pagedTimeline(all))
      const store = makeStore()

      await store.loadLatest()
      expect(store.atEnd.value).toBe(true)

      await store.jumpTo(150)
      expect(store.atEnd.value).toBe(false)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])

      await store.loadNewer()
      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$1',
        '$2',
        '$3',
      ])
      // The run reached the present, but only an *empty* probe proves it.
      expect(store.atEnd.value).toBe(false)
      await store.loadNewer()
      expect(store.atEnd.value).toBe(true)
    })

    it('a failed head refetch after a jump leaves atEnd false', async () => {
      const all = [event('$1', 100), event('$2', 200), event('$3', 300)]
      server.use(pagedTimeline(all))
      const store = makeStore()

      await store.jumpTo(150)
      expect(store.atEnd.value).toBe(false)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])

      // The reconnect gap-fill hits a briefly-unreachable server: `atEnd`
      // must not latch true before the head fetch settles, or live frames
      // would splice the present onto the parked historical slice.
      server.use(
        http.get(TIMELINE_PATH, () =>
          HttpResponse.json({ error: 'boom' }, { status: 500 }),
        ),
      )
      await store.loadLatest()
      expect(store.atEnd.value).toBe(false)

      store.ingestLive(event('$4', 400))
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
    })

    it('shrinks the probe window past a full page that would hide a gap', async () => {
      // 120 events one ms apart above the pivot: the first probes return a
      // full page floating entirely above ts=1000, which must narrow the
      // window rather than splice a hole under the page (50 < 120).
      const all = [
        event('$pivot', 1000),
        ...Array.from({ length: 120 }, (_, i) => event(`$n${i}`, 1001 + i)),
      ]
      server.use(pagedTimeline(all))
      const store = makeStore()

      await store.jumpTo(1000)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$pivot'])

      await store.loadNewer()
      const ids = store.events.value.map((e) => e.event_id)
      // Contiguity: whatever arrived starts directly above the pivot.
      expect(ids[0]).toBe('$pivot')
      expect(ids[1]).toBe('$n0')
      expect(ids.length).toBeGreaterThan(1)
      // No holes anywhere in the appended run.
      const timestamps = store.events.value.map((e) => e.origin_ts)
      for (let i = 1; i < timestamps.length; i += 1) {
        expect(timestamps[i]).toBe(timestamps[i - 1] + 1)
      }
    })

    it('crosses an origin_ts tie at the loaded tail without dropping events', async () => {
      // $b shares $a's millisecond and is not loaded. A strict `> pivot`
      // bound would read the probe as "nothing newer" at pivot=$a, flip
      // atEnd, and strand $b and $c — ties are routine in a send burst.
      const all = [event('$a', 200), event('$b', 200), event('$c', 300)]
      server.use(
        http.get(TIMELINE_PATH, ({ request }) => {
          const atTs = new URL(request.url).searchParams.get('at_ts')
          if (atTs === '200') {
            // The jump page cuts inside the tie group (a limit boundary).
            return HttpResponse.json({
              data: { events: [event('$a', 200)], next_cursor: null },
            })
          }
          let pool = [...all].sort((x, y) => y.origin_ts - x.origin_ts)
          if (atTs !== null) {
            pool = pool.filter((e) => e.origin_ts <= Number(atTs))
          }
          return HttpResponse.json({
            data: { events: pool, next_cursor: null },
          })
        }),
      )
      const store = makeStore()
      await store.jumpTo(200)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$a'])

      await store.loadNewer()
      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$a',
        '$b',
        '$c',
      ])
      expect(store.atEnd.value).toBe(false)
    })

    it('crosses a quiet gap under a burst wider than one page', async () => {
      // Nothing for 4 seconds above the pivot, then 60 events in one burst:
      // no single at_ts window both overlaps the tail and returns a non-full
      // page of the burst, so the probe must stitch an overlap page to a
      // floating page whose bottom meets the proven-covered range.
      const all = [
        event('$pivot', 1000),
        ...Array.from({ length: 60 }, (_, i) => event(`$b${i}`, 5000 + i)),
      ]
      server.use(pagedTimeline(all))
      const store = makeStore()

      await store.jumpTo(1000)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$pivot'])

      await store.loadNewer()
      expect(store.events.value).toHaveLength(61)
      expect(store.events.value.at(-1)?.event_id).toBe('$b59')
      const timestamps = store.events.value.map((e) => e.origin_ts)
      for (let i = 2; i < timestamps.length; i += 1) {
        expect(timestamps[i]).toBe(timestamps[i - 1] + 1)
      }

      await store.loadNewer()
      expect(store.atEnd.value).toBe(true)
    })

    it('walks under a floating page instead of bouncing between two probes', async () => {
      // The production shape (a bridge renaming a room in bursts): nothing for
      // 20 h above the pivot, then 60 events a minute apart. The probe a day
      // up returns a full page floating above the tail, and the probe 12 h up
      // proves only the quiet stretch. Aiming by a window measured from the
      // pivot doubled back to the floating page and halved back to 12 h until
      // the budget ran out, and the slice never moved. Halving the gap
      // instead fixed that, but took a read per bit of it; one read just
      // under the floating page proves the quiet stretch at once.
      const HOUR = 3_600_000
      const pivot = 1000
      const burst = Array.from({ length: 60 }, (_, i) =>
        event(`$b${i}`, pivot + 20 * HOUR + i * 60_000),
      )
      const probes: number[] = []
      server.use(
        // Records, then falls through to the paged history behind it.
        http.get(TIMELINE_PATH, ({ request }) => {
          const atTs = new URL(request.url).searchParams.get('at_ts')
          if (atTs !== null) probes.push(Number(atTs))
        }),
        pagedTimeline([event('$pivot', pivot), ...burst]),
      )
      const store = makeStore()
      await store.jumpTo(pivot)
      probes.length = 0

      await store.loadNewer()

      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$pivot',
        ...burst.map((e) => e.event_id),
      ])
      // A day up floats; just under that page reaches the pivot and joins.
      expect(probes).toEqual([pivot + 24 * HOUR, burst[10].origin_ts - 1])
    })

    it('suppresses live appends while jumped, resumes at the end', async () => {
      const all = [event('$1', 100), event('$2', 200)]
      server.use(pagedTimeline(all))
      const store = makeStore()

      await store.jumpTo(100)
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])

      // A frame from the present must not splice onto a slice parked at 100…
      store.ingestLive(event('$live', 5000))
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
      // …but a replacement of a *loaded* row still applies.
      store.ingestLive(event('$1', 100, { body: 'edited' }))
      expect(store.events.value[0].body).toBe('edited')

      // Catch up: the run appends, a second (empty) probe flips atEnd,
      // and live appends work again.
      await store.loadNewer()
      await store.loadNewer()
      expect(store.atEnd.value).toBe(true)
      store.ingestLive(event('$live', 5000))
      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$1',
        '$2',
        '$live',
      ])
    })

    it('keeps local echoes at the tail across a loadNewer append', async () => {
      const all = [event('$1', 100), event('$2', 200)]
      server.use(
        pagedTimeline(all),
        http.post(SEND_PATH, () =>
          HttpResponse.json(
            { error: { code: 'forbidden', message: 'nope' } },
            { status: 403 },
          ),
        ),
      )
      const store = makeStore()
      await store.jumpTo(100)
      // A failed send leaves a retryable echo at the tail (WCR rule); it must
      // stay the last row when history grows underneath it.
      await store.send('draft', { senderId: '@alice:hs' })
      await store.loadNewer()
      const ids = store.events.value.map((e) => e.event_id)
      expect(ids.slice(0, 2)).toEqual(['$1', '$2'])
      expect(store.events.value.at(-1)?.localEcho?.status).toBe('failed')
    })
  })

  it('loadOlder reports a landed page, an empty one included', async () => {
    let calls = 0
    server.use(
      http.get(TIMELINE_PATH, () => {
        calls += 1
        if (calls === 1) {
          return HttpResponse.json({
            data: { events: [event('$2', 200)], next_cursor: 'c1' },
          })
        }
        if (calls === 2) {
          // Landed, cursor moved on, nothing in it for this view.
          return HttpResponse.json({ data: { events: [], next_cursor: 'c2' } })
        }
        return HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        })
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    // An empty page is progress: the cursor moved, so paging can continue.
    expect(await store.loadOlder()).toBe(true)
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$2'])

    expect(await store.loadOlder()).toBe(true)
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1', '$2'])

    // Out of history: nothing was fetched, so the caller must stop.
    expect(store.atStart.value).toBe(true)
    expect(await store.loadOlder()).toBe(false)
  })

  it('loadOlder reports a failed fetch and clears its in-flight flag', async () => {
    let calls = 0
    server.use(
      http.get(TIMELINE_PATH, () => {
        calls += 1
        return calls === 1
          ? HttpResponse.json({
              data: { events: [event('$2', 200)], next_cursor: 'c1' },
            })
          : HttpResponse.error()
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    expect(await store.loadOlder()).toBe(false)
    // A latched flag would make every later page a silent no-op.
    expect(store.loadingOlder.value).toBe(false)
  })

  describe('retained-slice bound', () => {
    /** History paged 50 at a time by an index cursor, newest page first. */
    function cursorPagedHistory(total: number) {
      // Ascending ts, so page 0 is the newest 50 and the cursor walks older.
      const all = Array.from({ length: total }, (_, i) =>
        event(`$e${i}`, (i + 1) * 100),
      )
      return http.get(TIMELINE_PATH, ({ request }) => {
        const params = new URL(request.url).searchParams
        const atTs = params.get('at_ts')
        if (atTs !== null) {
          // The newest page at or before `at_ts`, as the endpoint serves it;
          // `loadNewer` probes with nothing else.
          const pool = all.filter((e) => e.origin_ts <= Number(atTs))
          return HttpResponse.json({
            data: { events: pool.slice(-50).reverse(), next_cursor: null },
          })
        }
        const cursor = params.get('cursor')
        const page = cursor === null ? 0 : Number(cursor)
        const end = total - page * 50
        const start = Math.max(0, end - 50)
        return HttpResponse.json({
          data: {
            events: all.slice(start, end).reverse(),
            next_cursor: start === 0 ? null : String(page + 1),
          },
        })
      })
    }

    it('drops the newest end once a scroll-back passes the cap', async () => {
      server.use(cursorPagedHistory(1000))
      const store = makeStore()
      await store.loadLatest()
      expect(store.atEnd.value).toBe(true)

      for (let page = 0; page < 15; page += 1) {
        await store.loadOlder()
      }

      // 16 pages fetched, 12 pages' worth kept — from the oldest end, which
      // is where the reader is.
      expect(store.events.value).toHaveLength(600)
      expect(store.events.value[0].event_id).toBe('$e200')
      expect(store.events.value.at(-1)?.event_id).toBe('$e799')
      // The slice no longer runs to the room's tail.
      expect(store.atEnd.value).toBe(false)
    })

    it('mayTrim refuses a page that would trim the tail, without fetching', async () => {
      let reads = 0
      server.use(
        // Counts, then falls through to the paged history behind it.
        http.get(TIMELINE_PATH, () => {
          reads += 1
        }),
        cursorPagedHistory(1000),
      )
      const store = makeStore()
      await store.loadLatest()
      // Eleven more pages reach the bound exactly; that one still fits.
      const keep = () => false
      for (let page = 0; page < 11; page += 1) {
        expect(await store.loadOlder({ mayTrim: keep })).toBe(true)
      }
      expect(store.events.value).toHaveLength(600)
      const before = store.events.value.map((e) => e.event_id)
      const readsBefore = reads

      expect(await store.loadOlder({ mayTrim: keep })).toBe(false)

      // Nothing fetched, nothing dropped, still at the live end.
      expect(reads).toBe(readsBefore)
      expect(store.events.value.map((e) => e.event_id)).toEqual(before)
      expect(store.events.value.at(-1)?.event_id).toBe('$e999')
      expect(store.atEnd.value).toBe(true)
      expect(store.atStart.value).toBe(false)

      // Without it, the same call pages and trims as before.
      expect(await store.loadOlder()).toBe(true)
      expect(store.events.value.at(-1)?.event_id).toBe('$e949')
      expect(store.atEnd.value).toBe(false)
    })

    it('mayTrim drops a page that live rows pushed over the bound in flight', async () => {
      let hold: Promise<void> | null = null
      const cursors: (string | null)[] = []
      server.use(
        // Records and optionally stalls, then falls through to the history.
        http.get(TIMELINE_PATH, async ({ request }) => {
          cursors.push(new URL(request.url).searchParams.get('cursor'))
          if (hold !== null) await hold
        }),
        cursorPagedHistory(1000),
      )
      const store = makeStore()
      await store.loadLatest()
      for (let page = 0; page < 10; page += 1) {
        await store.loadOlder()
      }
      expect(store.events.value).toHaveLength(550)

      let release = () => {}
      hold = new Promise((resolve) => {
        release = resolve
      })
      const older = store.loadOlder({ mayTrim: () => false })
      // One live row lands while the page is in flight: 551 + 50 > 600.
      store.ingestLive(event('$live', 500_000))
      release()

      expect(await older).toBe(false)
      expect(store.events.value).toHaveLength(551)
      expect(store.events.value.at(-1)?.event_id).toBe('$live')
      expect(store.atEnd.value).toBe(true)
      // The cursor did not move: a later read asks for the same page.
      hold = null
      await store.loadOlder()
      expect(cursors.at(-1)).toBe(cursors.at(-2))
    })

    it('mayTrim is shown exactly the newest rows the page would drop', async () => {
      server.use(cursorPagedHistory(1000))
      const store = makeStore()
      await store.loadLatest()
      for (let page = 0; page < 11; page += 1) {
        await store.loadOlder()
      }
      expect(store.events.value).toHaveLength(600)

      const seen: string[][] = []
      const allow = (dropped: readonly { event_id: string }[]) => {
        seen.push(dropped.map((e) => e.event_id))
        return true
      }
      expect(await store.loadOlder({ mayTrim: allow })).toBe(true)

      // Asked twice, before and after the fetch, about the same 50 rows.
      const newest = Array.from({ length: 50 }, (_, i) => `$e${950 + i}`)
      expect(seen).toEqual([newest, newest])
      expect(store.events.value.at(-1)?.event_id).toBe('$e949')
      expect(store.atEnd.value).toBe(false)
    })

    it("refusal 'grow' keeps the newest rows, up to twice the bound", async () => {
      server.use(cursorPagedHistory(2000))
      const store = makeStore()
      await store.loadLatest()
      for (let page = 0; page < 11; page += 1) {
        await store.loadOlder()
      }
      expect(store.events.value).toHaveLength(600)
      const keep = () => false

      // Refused trims grow the slice instead, and the cursor moves on.
      for (let page = 0; page < 12; page += 1) {
        expect(await store.loadOlder({ mayTrim: keep, refusal: 'grow' })).toBe(
          true,
        )
      }
      expect(store.events.value).toHaveLength(1200)
      expect(store.events.value[0].event_id).toBe('$e800')
      expect(store.events.value.at(-1)?.event_id).toBe('$e1999')
      expect(store.atEnd.value).toBe(true)

      // Past the ceiling, the trim applies again.
      expect(await store.loadOlder({ mayTrim: keep, refusal: 'grow' })).toBe(
        true,
      )
      expect(store.events.value).toHaveLength(1200)
      expect(store.events.value[0].event_id).toBe('$e750')
      expect(store.events.value.at(-1)?.event_id).toBe('$e1949')
      expect(store.atEnd.value).toBe(false)

      // An automatic page with the tail kept is still refused outright.
      expect(await store.loadOlder({ mayTrim: keep })).toBe(false)
      expect(store.events.value[0].event_id).toBe('$e750')
    })

    it('a trimmed slice stops taking live events and walks back forward', async () => {
      server.use(cursorPagedHistory(1000))
      const store = makeStore()
      await store.loadLatest()
      for (let page = 0; page < 15; page += 1) {
        await store.loadOlder()
      }
      expect(store.atEnd.value).toBe(false)

      // Parked in history: a live frame must not splice the present onto the
      // past — exactly the rule a date jump already relies on.
      store.ingestLive(event('$live', 500_000))
      expect(store.events.value.at(-1)?.event_id).toBe('$e799')

      // Coming back down walks forward through what the trim dropped, with
      // no hole at the seam.
      await store.loadNewer()
      const ids = store.events.value.map((e) => e.event_id)
      expect(ids.at(-1)).not.toBe('$e799')
      expect(ids[ids.indexOf('$e799') + 1]).toBe('$e800')
    })

    it('never trims a pending local echo off the tail', async () => {
      server.use(
        cursorPagedHistory(1000),
        http.post(SEND_PATH, () =>
          HttpResponse.json({ data: { event_id: '$sent' } }),
        ),
        // The reconcile misses, so the echo stays pending across the trim.
        http.get(EVENT_PATH, () => new HttpResponse(null, { status: 404 })),
      )
      const store = makeStore()
      await store.loadLatest()
      await store.send('unsent work', { senderId: '@alice:hs' })
      expect(store.events.value.at(-1)?.localEcho?.status).toBe('pending')

      for (let page = 0; page < 15; page += 1) {
        await store.loadOlder()
      }

      const echoes = store.events.value.filter((e) => e.localEcho !== undefined)
      expect(echoes).toHaveLength(1)
      expect(echoes[0].localEcho?.body).toBe('unsent work')
      // It rides at the tail, after the retained history.
      expect(store.events.value.at(-1)?.localEcho?.status).toBe('pending')
    })

    it('a reconnect leaves a trimmed slice parked instead of teleporting', async () => {
      server.use(cursorPagedHistory(1000))
      const store = makeStore()
      await store.loadLatest()
      for (let page = 0; page < 15; page += 1) {
        await store.loadOlder()
      }
      const parked = store.events.value.map((e) => e.event_id)

      // The gap-fill head shares nothing with a slice this far back. Without
      // the parked check it replaced the slice wholesale, yanking a reader
      // hundreds of events forward mid-scroll-back.
      await store.loadLatest()

      expect(store.events.value.map((e) => e.event_id)).toEqual(parked)
      expect(store.atEnd.value).toBe(false)
    })

    it('keeps a pending echo when a disjoint head replaces the slice', async () => {
      let head = 0
      server.use(
        http.get(TIMELINE_PATH, () => {
          head += 1
          return HttpResponse.json({
            data:
              head === 1
                ? { events: [event('$3', 300)], next_cursor: 'c1' }
                : { events: [event('$9', 900)], next_cursor: 'c8' },
          })
        }),
        http.post(SEND_PATH, () =>
          HttpResponse.json(
            { error: { code: 'forbidden', message: 'nope' } },
            { status: 403 },
          ),
        ),
      )
      const store = makeStore()
      await store.loadLatest()
      expect(await store.send('unsent work', { senderId: '@alice:hs' })).toBe(
        false,
      )

      // The head shares nothing with the loaded slice, so the *history* is
      // replaced — but an unsent send is not history, and no server page can
      // speak to it. Dropping it here is how a re-entered room used to lose
      // the user's failed message.
      await store.loadLatest()

      expect(store.events.value.map((e) => e.event_id)).toEqual([
        '$9',
        expect.stringMatching(/^local:/) as unknown as string,
      ])
      expect(store.events.value[1].localEcho?.status).toBe('failed')
      expect(store.atEnd.value).toBe(true)
    })

    it('drops an echo the disjoint head turns out to confirm', async () => {
      let head = 0
      server.use(
        http.get(TIMELINE_PATH, () => {
          head += 1
          return HttpResponse.json({
            data:
              head === 1
                ? { events: [event('$3', 300)], next_cursor: 'c1' }
                : {
                    events: [
                      event('$9', 900, {
                        origin_ts: Date.now(),
                        sender: '@alice:hs',
                        body: 'landed after all',
                      }),
                    ],
                    next_cursor: 'c8',
                  },
          })
        }),
        // The send reached the server and the response never came back, so
        // the echo is still *pending*. A confirming page may also drop an echo
        // that may have been sent (`mayHaveSent`, covered in
        // `timeline-unknown-send.test.ts`), but never one that was definitely
        // refused: that belongs to the user, to retry or discard.
        http.post(SEND_PATH, () => new Promise<Response>(() => {})),
      )
      const store = makeStore()
      await store.loadLatest()
      const inFlight = store.send('landed after all', { senderId: '@alice:hs' })
      expect(store.events.value.at(-1)?.localEcho?.status).toBe('pending')

      await store.loadLatest()
      void inFlight

      // One row, the confirmed one — not the echo beside its own event.
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$9'])
    })

    describe('a pending echo that repeats an older message', () => {
      // A file sent a second time has the same body, its filename, and its
      // upload can outlast a reconnect, which reads the head again.
      // Recent, so that only its arrival order says it came before the send.
      const older = event('$old', 100, {
        origin_ts: Date.now(),
        sender: '@alice:hs',
        body: 'a.bin',
      })
      const heads = (...pages: EventDto[][]) => {
        let head = 0
        server.use(
          http.get(TIMELINE_PATH, () =>
            HttpResponse.json({
              data: {
                events: pages[Math.min(head++, pages.length - 1)],
                next_cursor: 'c1',
              },
            }),
          ),
          http.post(SEND_PATH, () => new Promise<Response>(() => {})),
        )
      }
      const ids = (store: ReturnType<typeof makeStore>) =>
        store.events.value.map((e) => e.event_id)
      const echo = expect.stringMatching(/^local:/) as unknown as string

      it('survives a head re-read that still holds that message', async () => {
        heads([older])
        const store = makeStore()
        await store.loadLatest()
        void store.send('a.bin', { senderId: '@alice:hs' })

        await store.loadLatest()

        expect(ids(store)).toEqual(['$old', echo])
      })

      it('survives re-entering the room at its head', async () => {
        heads([older])
        const store = makeStore()
        await store.loadLatest()
        void store.send('a.bin', { senderId: '@alice:hs' })

        store.resumeAtHead()
        await store.loadLatest()

        expect(ids(store)).toEqual(['$old', echo])
      })

      it('is still confirmed by its own event, beside that message', async () => {
        const own = event('$new', 200, {
          origin_ts: Date.now(),
          sender: '@alice:hs',
          body: 'a.bin',
        })
        heads([older], [own, older])
        const store = makeStore()
        await store.loadLatest()
        void store.send('a.bin', { senderId: '@alice:hs' })

        await store.loadLatest()

        expect(ids(store)).toEqual(['$old', '$new'])
      })

      describe('when the send began away from the newest messages', () => {
        const newest = { ...older, arrival_order: 500 }
        const history = event('$then', 100)

        it('survives the return, with that message seen in a page', async () => {
          heads([newest], [history], [newest])
          const store = makeStore()
          await store.loadLatest()
          await store.jumpTo(150)
          void store.send('a.bin', { senderId: '@alice:hs' })

          store.resumeAtHead()
          await store.loadLatest()

          expect(ids(store)).toEqual(['$old', echo])
        })

        it('survives the return, with that message seen only live', async () => {
          heads([history], [newest])
          const store = makeStore()
          await store.jumpTo(150)
          // Not appended: the slice does not end at the room's tail.
          store.ingestLive(newest)
          expect(ids(store)).toEqual(['$then'])
          void store.send('a.bin', { senderId: '@alice:hs' })

          store.resumeAtHead()
          await store.loadLatest()

          expect(ids(store)).toEqual(['$old', echo])
        })

        it('survives when that message was itself just sent', async () => {
          heads([history], [newest])
          const store = makeStore()
          await store.loadLatest()
          server.use(
            http.post(
              SEND_PATH,
              () => HttpResponse.json({ data: { event_id: '$old' } }),
              { once: true },
            ),
            http.get(EVENT_PATH, () => HttpResponse.json({ data: newest })),
          )
          await store.send('a.bin', { senderId: '@alice:hs' })
          expect(ids(store)).toEqual(['$then', '$old'])
          void store.send('a.bin', { senderId: '@alice:hs' })

          store.resumeAtHead()
          await store.loadLatest()

          expect(ids(store)).toEqual(['$old', echo])
        })
      })
    })

    it('still gap-fills a slice that claimed to be at the tail', async () => {
      let head = 0
      server.use(
        http.get(TIMELINE_PATH, () => {
          head += 1
          return HttpResponse.json({
            data:
              head === 1
                ? { events: [event('$3', 300)], next_cursor: 'c1' }
                : { events: [event('$9', 900)], next_cursor: 'c8' },
          })
        }),
      )
      const store = makeStore()
      await store.loadLatest()
      expect(store.atEnd.value).toBe(true)

      // A real gap opened while offline: the slice said it was at the tail
      // and is not, so the head must still replace it.
      await store.loadLatest()
      expect(store.events.value.map((e) => e.event_id)).toEqual(['$9'])
      expect(store.atEnd.value).toBe(true)
    })
  })

  it('resolves reply targets locally, then by fetch, caching misses', async () => {
    const reply = event('$reply', 300, {
      relates_to: { 'm.in_reply_to': { event_id: '$1' } },
    })
    const farReply = event('$far', 400, {
      relates_to: { 'm.in_reply_to': { event_id: '$outside' } },
    })
    let fetchedIds: string[] = []
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: {
            events: [farReply, reply, event('$1', 100)],
            next_cursor: null,
          },
        }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/events/:eventId`,
        ({ params }) => {
          fetchedIds.push(params.eventId as string)
          return HttpResponse.json({ data: event('$outside', 50) })
        },
      ),
    )

    const store = makeStore()
    await store.loadLatest()

    // $1 resolved from the loaded slice without a fetch.
    expect(store.replyTargets.value.get('$1')?.event_id).toBe('$1')
    await vi.waitFor(() =>
      expect(store.replyTargets.value.get('$outside')?.origin_ts).toBe(50),
    )
    expect(fetchedIds).toEqual(['$outside'])

    // Reloading does not refetch already-resolved targets.
    fetchedIds = []
    await store.loadLatest()
    await new Promise((resolve) => setTimeout(resolve, 5))
    expect(fetchedIds).toEqual([])
  })

  it('surfaces page-fetch errors', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json(
          { error: { code: 'not_found', message: 'no such room' } },
          { status: 404 },
        ),
      ),
    )
    const store = makeStore()
    await store.loadLatest()
    expect(store.error.value).toBe('no such room')
    expect(store.loading.value).toBe(false)
  })
})

describe('ingestLive', () => {
  it('appends an unseen live event', () => {
    const store = makeStore()
    store.ingestLive(event('$live', 500))
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$live'])
  })

  it('keeps a live event that arrives while the head page is in flight', async () => {
    // The page is issued before the event exists, so it cannot contain it,
    // and `applyHead` replaces a non-overlapping slice wholesale. Without
    // buffering the frame is dropped outright — a message lost, not delayed,
    // for anyone who opens a room while someone is typing.
    let release = (): void => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(TIMELINE_PATH, async () => {
        await held
        return HttpResponse.json({
          data: { events: [event('$seeded', 100)], next_cursor: null },
        })
      }),
    )
    const store = makeStore()
    const load = store.loadLatest()

    store.ingestLive(event('$live', 200))

    release()
    await load

    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$seeded',
      '$live',
    ])
  })

  it('keeps a live event that arrives while a head refresh is in flight', async () => {
    // The re-entry path (ADR 0085's timeline cache): `loadLatest` sees a
    // populated slice and calls `refreshHead`, which deliberately never raises
    // `loading` — blanking the timeline on every reconnect is what that
    // avoids. So gating the buffer on `loading` missed this path entirely, and
    // a frame arriving during the refresh was dropped by `foldHead`'s
    // disjoint-replace exactly as it was on the cold path (review on #465).
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$stale', 100)], next_cursor: null },
        }),
      ),
    )
    const store = makeStore()
    await store.loadLatest()
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$stale'])

    // Now the head has moved on entirely: the refreshed page shares nothing
    // with the loaded slice, which is what sends `foldHead` down its
    // wholesale-replace branch.
    let release = (): void => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(TIMELINE_PATH, async () => {
        await held
        return HttpResponse.json({
          // Server order: newest first.
          data: { events: [event('$fresh', 300)], next_cursor: null },
        })
      }),
    )
    const refresh = store.loadLatest()
    store.ingestLive(event('$live', 400))
    release()
    await refresh

    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$fresh',
      '$live',
    ])
  })

  it('keeps a live event that arrives during an overlapping refresh at the tail', async () => {
    // The merge branch files every loaded row the head page lacks as older
    // history, ahead of the page. A frame that arrived *while* the page was in
    // flight is not history — it postdates the fetch — and filing it there
    // left it sandwiched between older rows for good (review on #465).
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          // Server order: newest first.
          data: {
            events: [event('$2', 200), event('$1', 100)],
            next_cursor: null,
          },
        }),
      ),
    )
    const store = makeStore()
    await store.loadLatest()

    let release = (): void => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(TIMELINE_PATH, async () => {
        await held
        return HttpResponse.json({
          // Overlaps the loaded slice at $2, so this merges rather than
          // replaces. It was issued before $new existed and so cannot carry it.
          data: {
            events: [event('$3', 250), event('$2', 200)],
            next_cursor: 'older',
          },
        })
      }),
    )
    const refresh = store.loadLatest()
    store.ingestLive(event('$new', 300))
    release()
    await refresh

    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$1',
      '$2',
      '$3',
      '$new',
    ])
  })

  it('re-reads the head when more arrived during a load than the log holds', async () => {
    // Replaying a log that has already trimmed part of the window would look
    // contiguous without being so — the oldest of the raced events silently
    // missing. So past the log's bound, the store re-reads the head instead.
    const raced = Array.from({ length: 51 }, (_, i) =>
      event(`$live-${i + 1}`, 1_000 + i),
    )
    let calls = 0
    let release = (): void => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(TIMELINE_PATH, async () => {
        calls += 1
        if (calls === 1) {
          await held
          return HttpResponse.json({
            data: { events: [event('$seeded', 100)], next_cursor: null },
          })
        }
        // The re-read: a head that now carries what was raced. Server order:
        // newest first.
        return HttpResponse.json({
          data: {
            events: [...raced].reverse().concat(event('$seeded', 100)),
            next_cursor: null,
          },
        })
      }),
    )
    const store = makeStore()
    const load = store.loadLatest()
    for (const e of raced) {
      store.ingestLive(e)
    }
    release()
    await load

    await vi.waitFor(() => {
      expect(calls).toBe(2)
      const ids = store.events.value.map((e) => e.event_id)
      // The first raced event is the one a partial replay would have lost.
      expect(ids).toContain('$live-1')
      expect(ids).toContain('$live-51')
    })
  })

  it('does not duplicate a held event the head page turns out to carry', async () => {
    let release = (): void => {}
    const held = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(TIMELINE_PATH, async () => {
        await held
        return HttpResponse.json({
          data: {
            // Server order: newest first.
            events: [event('$live', 200), event('$seeded', 100)],
            next_cursor: null,
          },
        })
      }),
    )
    const store = makeStore()
    const load = store.loadLatest()
    store.ingestLive(event('$live', 200))
    release()
    await load

    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$seeded',
      '$live',
    ])
  })

  it('ignores events for another room or account', () => {
    const store = makeStore()
    store.ingestLive(event('$a', 1, { room_id: '!elsewhere:hs' }))
    store.ingestLive(
      event('$b', 2, { account_id: '6b53f7f0-0000-4000-8000-999999999999' }),
    )
    expect(store.events.value).toHaveLength(0)
  })

  it('replaces a known id in place (a live edit)', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        }),
      ),
    )
    const store = makeStore()
    await store.loadLatest()

    store.ingestLive(event('$1', 100, { body: 'edited', edited: true }))
    expect(store.events.value).toHaveLength(1)
    expect(store.events.value[0].body).toBe('edited')
  })

  it('refreshes a live reaction target instead of appending the raw relation', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        }),
      ),
      http.get(EVENT_PATH, ({ params }) => {
        expect(params.eventId).toBe('$1')
        return HttpResponse.json({
          data: event('$1', 100, {
            reactions: {
              '🔥': {
                count: 1,
                me: false,
                senders: ['@bob:hs'],
                my_event_ids: [],
              },
            },
          }),
        })
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    store.ingestLive(
      event('$rx', 101, {
        sender: '@bob:hs',
        type: 'm.reaction',
        body: null,
        relates_to: {
          rel_type: 'm.annotation',
          event_id: '$1',
          key: '🔥',
        },
      }),
    )

    await vi.waitFor(() =>
      expect(store.events.value[0].reactions?.['🔥']?.count).toBe(1),
    )
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
  })

  it('refreshes a loaded reaction target when a live redaction withdraws my reaction', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: {
            events: [
              event('$1', 100, {
                reactions: {
                  '🔥': {
                    count: 1,
                    me: true,
                    senders: ['@alice:hs'],
                    my_event_ids: ['$rx'],
                  },
                },
              }),
            ],
            next_cursor: null,
          },
        }),
      ),
      http.get(EVENT_PATH, ({ params }) => {
        expect(params.eventId).toBe('$1')
        return HttpResponse.json({
          data: event('$1', 100, { reactions: null }),
        })
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    store.ingestLive(
      event('$redact', 101, {
        type: 'm.room.redaction',
        body: null,
        content: { redacts: '$rx' },
      }),
    )

    await vi.waitFor(() => expect(store.events.value[0].reactions).toBeNull())
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
  })

  it('refreshes a live reaction target when a later live redaction withdraws it', async () => {
    let fetches = 0
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        }),
      ),
      http.get(EVENT_PATH, ({ params }) => {
        expect(params.eventId).toBe('$1')
        fetches += 1
        return HttpResponse.json({
          data:
            fetches === 1
              ? event('$1', 100, {
                  reactions: {
                    '🔥': {
                      count: 1,
                      me: false,
                      senders: ['@bob:hs'],
                      my_event_ids: [],
                    },
                  },
                })
              : event('$1', 100, { reactions: null }),
        })
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    store.ingestLive(
      event('$rx', 101, {
        sender: '@bob:hs',
        type: 'm.reaction',
        body: null,
        relates_to: {
          rel_type: 'm.annotation',
          event_id: '$1',
          key: '🔥',
        },
      }),
    )
    await vi.waitFor(() =>
      expect(store.events.value[0].reactions?.['🔥']?.count).toBe(1),
    )

    store.ingestLive(
      event('$redact', 102, {
        sender: '@bob:hs',
        type: 'm.room.redaction',
        body: null,
        content: { redacts: '$rx' },
      }),
    )

    await vi.waitFor(() => expect(store.events.value[0].reactions).toBeNull())
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
  })

  it('refreshes a live replacement target instead of appending the raw edit', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        }),
      ),
      http.get(EVENT_PATH, ({ params }) => {
        expect(params.eventId).toBe('$1')
        return HttpResponse.json({
          data: event('$1', 100, { body: 'edited', edited: true }),
        })
      }),
    )
    const store = makeStore()
    await store.loadLatest()

    store.ingestLive(
      event('$edit', 101, {
        body: 'edited',
        relates_to: {
          rel_type: 'm.replace',
          event_id: '$1',
        },
      }),
    )

    await vi.waitFor(() => expect(store.events.value[0].body).toBe('edited'))
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
  })

  it('drops a pending local echo the live event confirms (own-send race)', async () => {
    const report = { device_count: 3, user_count: 2 }
    server.use(
      http.post(SEND_PATH, () =>
        HttpResponse.json({
          data: { event_id: '$real', room_key_withheld: report },
        }),
      ),
      // The reconcile GET misses, so the echo is still pending when the live
      // frame for the same send arrives.
      http.get(EVENT_PATH, () => new HttpResponse(null, { status: 404 })),
    )
    const store = makeStore()
    await store.send('hello', { senderId: '@alice:hs' })
    expect(store.events.value).toHaveLength(1)
    expect(store.events.value[0].localEcho?.status).toBe('pending')

    store.ingestLive(
      event('$real', 999, { sender: '@alice:hs', body: 'hello' }),
    )
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$real'])
    expect(store.events.value[0].localEcho).toBeUndefined()
    expect(store.events.value[0].room_key_withheld).toEqual(report)

    store.ingestLive(
      event('$real', 999, { sender: '@alice:hs', body: 'hello' }),
    )
    expect(store.events.value[0].room_key_withheld).toEqual(report)
  })

  it('carries the send report through a single-event refetch and hides it on redaction', async () => {
    const report = { device_count: 3, user_count: 2 }
    let sent = event('$real', 100, { body: 'hello' })
    server.use(
      http.post(SEND_PATH, () =>
        HttpResponse.json({
          data: { event_id: sent.event_id, room_key_withheld: report },
        }),
      ),
      http.get(EVENT_PATH, () => HttpResponse.json({ data: sent })),
    )
    const store = makeStore()
    await store.send('hello', { senderId: '@alice:hs' })

    sent = { ...sent, body: 'edited', edited: true }
    store.ingestLive(
      event('$edit', 101, {
        relates_to: { rel_type: 'm.replace', event_id: sent.event_id },
      }),
    )
    await vi.waitFor(() => expect(store.events.value[0].body).toBe('edited'))
    expect(store.events.value[0].room_key_withheld).toEqual(report)

    sent = { ...sent, body: null, redacted: true }
    store.ingestLive(
      event('$edit-again', 102, {
        relates_to: { rel_type: 'm.replace', event_id: sent.event_id },
      }),
    )
    await vi.waitFor(() => expect(store.events.value[0].redacted).toBe(true))
    expect(store.events.value[0].room_key_withheld).toBeUndefined()
  })

  it('one frame confirms only one of two identical pending echoes (WCR-07)', async () => {
    let sends = 0
    server.use(
      http.post(SEND_PATH, () => {
        sends += 1
        return HttpResponse.json({ data: { event_id: `$s${sends}` } })
      }),
      // Reconcile misses, so both echoes stay pending — the frames are the
      // only confirmation path, as when the broadcast beats the reconcile.
      http.get(EVENT_PATH, () => new HttpResponse(null, { status: 404 })),
    )
    const store = makeStore()
    await store.send('ok', { senderId: '@alice:hs' })
    await store.send('ok', { senderId: '@alice:hs' })
    expect(store.events.value).toHaveLength(2)

    // The first frame must not sweep away both same-body echoes: the bus is
    // lossy, and the second send still needs its own confirmation.
    store.ingestLive(event('$s1', 900, { sender: '@alice:hs', body: 'ok' }))
    expect(store.events.value).toHaveLength(2)
    // The confirmation replaces the echo *in place* (ADR 0081). It used to be
    // dropped and appended, which put the first send behind the second — wrong
    // chronologically here, and order-destroying for a multi-image batch.
    expect(store.events.value[0].event_id).toBe('$s1')
    expect(store.events.value[1].event_id).toMatch(/^local:/)
    expect(store.events.value[1].localEcho?.status).toBe('pending')

    store.ingestLive(event('$s2', 901, { sender: '@alice:hs', body: 'ok' }))
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$s1', '$s2'])
  })

  it('reconcile drops the echo instead of duplicating an event the frame already appended (WCR-07)', async () => {
    let releaseReconcile!: () => void
    const reconcileGate = new Promise<void>((resolve) => {
      releaseReconcile = resolve
    })
    server.use(
      http.post(SEND_PATH, () =>
        HttpResponse.json({ data: { event_id: '$real' } }),
      ),
      http.get(EVENT_PATH, async () => {
        await reconcileGate
        return HttpResponse.json({
          data: event('$real', 999, { sender: '@alice:hs', body: 'hello' }),
        })
      }),
    )
    const store = makeStore()
    // No senderId (rooms not loaded yet): the echo's sender is '', so the
    // live frame's confirmsEcho match misses and the frame appends $real
    // beside the still-pending echo.
    const sending = store.send('hello')
    await Promise.resolve()
    store.ingestLive(
      event('$real', 999, { sender: '@alice:hs', body: 'hello' }),
    )
    expect(store.events.value).toHaveLength(2)

    releaseReconcile()
    await sending

    // The reconcile must not turn the echo into a second $real row.
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$real'])
  })

  it('on a thread timeline, takes only its own thread replies', () => {
    const store = makeStore('$root')
    store.ingestLive(
      event('$reply', 1, {
        relates_to: { rel_type: 'm.thread', event_id: '$root' },
      }),
    )
    store.ingestLive(
      event('$other', 2, {
        relates_to: { rel_type: 'm.thread', event_id: '$otherroot' },
      }),
    )
    store.ingestLive(event('$plain', 3))
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$reply'])
  })
})

describe('inReplyToId', () => {
  it('extracts the reply target and tolerates junk', () => {
    expect(
      inReplyToId(
        event('$r', 1, { relates_to: { 'm.in_reply_to': { event_id: '$t' } } }),
      ),
    ).toBe('$t')
    expect(inReplyToId(event('$r', 1))).toBeNull()
    expect(
      inReplyToId(event('$r', 1, { relates_to: { rel_type: 'm.thread' } })),
    ).toBeNull()
    expect(
      inReplyToId(
        event('$r', 1, {
          relates_to: {
            rel_type: 'm.thread',
            event_id: '$root',
            is_falling_back: true,
            'm.in_reply_to': {
              event_id: '$root',
            },
          },
        }),
      ),
    ).toBeNull()
    expect(
      inReplyToId(
        event('$r', 1, {
          relates_to: {
            rel_type: 'm.thread',
            event_id: '$root',
            is_falling_back: false,
            'm.in_reply_to': {
              event_id: '$reply',
            },
          },
        }),
      ),
    ).toBe('$reply')
    expect(
      inReplyToId(
        event('$r', 1, { relates_to: { 'm.in_reply_to': { event_id: 42 } } }),
      ),
    ).toBeNull()
  })
})

/**
 * `loading` means "there is nothing to show yet", not "a request is in
 * flight". RoomPage swaps the whole timeline for "Loading messages…" while it
 * is true, and the reconnect gap-fill (ADR 0061) calls `loadLatest` on an
 * already-loaded slice — so a socket that drops and reopens blanked the
 * timeline each time. On a phone the sidebar is hidden and the timeline is the
 * entire view, which made every reconnect look like a page reload.
 */
describe('a reload over an existing slice', () => {
  const page = (events: EventDto[]) =>
    HttpResponse.json({ data: { events, next_cursor: null } })

  it('never raises `loading` once a slice is on screen', async () => {
    server.use(http.get(TIMELINE_PATH, () => page([event('$1', 100)])))
    const store = makeStore()
    await store.loadLatest()
    expect(store.events.value).toHaveLength(1)

    // Watch `loading` for the whole of the gap-fill, not just at its end.
    const seen: boolean[] = []
    const stop = store.loading.subscribe((value) => seen.push(value))

    server.use(
      http.get(TIMELINE_PATH, () => page([event('$2', 200), event('$1', 100)])),
    )
    await store.loadLatest()
    stop()

    expect(seen).not.toContain(true)
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1', '$2'])
  })

  it('still raises `loading` for the very first page', async () => {
    server.use(http.get(TIMELINE_PATH, () => page([event('$1', 100)])))
    const store = makeStore()
    expect(store.loading.value).toBe(true)

    const seen: boolean[] = []
    const stop = store.loading.subscribe((value) => seen.push(value))
    await store.loadLatest()
    stop()

    expect(seen).toContain(true)
    expect(store.loading.value).toBe(false)
  })

  it('keeps the old slice visible when the refetch fails', async () => {
    server.use(http.get(TIMELINE_PATH, () => page([event('$1', 100)])))
    const store = makeStore()
    await store.loadLatest()

    server.use(
      http.get(TIMELINE_PATH, () => HttpResponse.json({}, { status: 503 })),
    )
    await store.loadLatest()

    expect(store.loading.value).toBe(false)
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$1'])
  })

  it('merges an overlapping head, keeping scroll-back and its cursor (WCR-05)', async () => {
    const cursors: (string | null)[] = []
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const cursor = new URL(request.url).searchParams.get('cursor')
        cursors.push(cursor)
        if (cursor === 'c1') {
          // The scroll-back page below the head.
          return HttpResponse.json({
            data: {
              events: [event('$2', 200), event('$1', 100)],
              next_cursor: 'c0',
            },
          })
        }
        if (cursor === 'c0') {
          return HttpResponse.json({
            data: { events: [], next_cursor: null },
          })
        }
        // Head reads: first [$3], then (after "reconnect") [$4, $3-edited].
        return cursors.filter((c) => c === null).length === 1
          ? HttpResponse.json({
              data: { events: [event('$3', 300)], next_cursor: 'c1' },
            })
          : HttpResponse.json({
              data: {
                events: [
                  event('$4', 400),
                  event('$3', 300, { body: 'edited while offline' }),
                ],
                next_cursor: 'c2',
              },
            })
      }),
    )

    const store = makeStore()
    await store.loadLatest()
    await store.loadOlder() // slice: $1 $2 $3, cursor c0

    // Reconnect gap-fill: the fresh head overlaps ($3), so the loaded
    // history must survive, the head's row wins by id, and the *old* cursor
    // keeps paginating from where scroll-back left off.
    await store.loadLatest()
    expect(store.events.value.map((e) => e.event_id)).toEqual([
      '$1',
      '$2',
      '$3',
      '$4',
    ])
    expect(store.events.value[2].body).toBe('edited while offline')

    await store.loadOlder()
    expect(cursors.at(-1)).toBe('c0')
    expect(store.atStart.value).toBe(true)
  })

  it('replaces the slice when the fresh head no longer overlaps it (WCR-05)', async () => {
    let heads = 0
    server.use(
      http.get(TIMELINE_PATH, ({ request }) => {
        const cursor = new URL(request.url).searchParams.get('cursor')
        if (cursor !== null) {
          expect(cursor).toBe('c8')
          return HttpResponse.json({
            data: { events: [event('$8', 800)], next_cursor: null },
          })
        }
        heads += 1
        return heads === 1
          ? HttpResponse.json({
              data: { events: [event('$1', 100)], next_cursor: null },
            })
          : HttpResponse.json({
              data: { events: [event('$9', 900)], next_cursor: 'c8' },
            })
      }),
    )

    const store = makeStore()
    await store.loadLatest()
    await store.loadLatest() // no shared id: the gap is real — replace

    expect(store.events.value.map((e) => e.event_id)).toEqual(['$9'])
    // Scroll-back continues from the *new* head's cursor.
    await store.loadOlder()
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$8', '$9'])
  })

  it('a merged head keeps pending echoes last and drops the one it confirms (WCR-05)', async () => {
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: { events: [event('$1', 100)], next_cursor: null },
        }),
      ),
      http.post(SEND_PATH, () =>
        HttpResponse.json({ data: { event_id: '$mine' } }),
      ),
      // Reconcile misses; the echo is still pending at gap-fill time.
      http.get(EVENT_PATH, () => new HttpResponse(null, { status: 404 })),
    )
    const store = makeStore()
    await store.loadLatest()
    await store.send('sent offline?', { senderId: '@alice:hs' })
    await store.send('still unconfirmed', { senderId: '@alice:hs' })

    // The reconnect head confirms the first send and brings a newcomer.
    server.use(
      http.get(TIMELINE_PATH, () =>
        HttpResponse.json({
          data: {
            events: [
              event('$mine', 300, {
                sender: '@alice:hs',
                body: 'sent offline?',
              }),
              event('$other', 250),
              event('$1', 100),
            ],
            next_cursor: null,
          },
        }),
      ),
    )
    await store.loadLatest()

    const ids = store.events.value.map((e) => e.event_id)
    expect(ids.slice(0, 3)).toEqual(['$1', '$other', '$mine'])
    // The unconfirmed echo survives, stays last, and stays pending.
    expect(ids).toHaveLength(4)
    expect(ids[3]).toMatch(/^local:/)
    expect(store.events.value[3].localEcho?.status).toBe('pending')
    expect(store.events.value[3].body).toBe('still unconfirmed')
  })
})

it('sends custom reaction names, retains aggregate names when toggling, and withdraws by event id', async () => {
  const bodies: unknown[] = []
  const withdrawals: string[] = []
  server.use(
    http.post(
      `${BASE_URL}/v1/accounts/:account/rooms/:room/events/:id/reactions`,
      async ({ request }) => {
        bodies.push(await request.json())
        return HttpResponse.json({ data: { event_id: '$rx' } })
      },
    ),
    http.delete(
      `${BASE_URL}/v1/accounts/:account/rooms/:room/events/:id`,
      ({ params }) => {
        withdrawals.push(String(params.id))
        return HttpResponse.json({ data: {} })
      },
    ),
    http.get(EVENT_PATH, () => HttpResponse.json({ data: event('$1', 100) })),
  )
  const store = makeStore()
  const key = 'mxc://hs/wave'
  const target = event('$1', 100)
  expect(await store.toggleReaction(target, key, 'wave')).toBe(true)
  expect(await store.toggleReaction(target, '👍')).toBe(true)
  const tally = {
    shortcode: 'wave',
    count: 1,
    me: false,
    senders: ['@bob:hs'],
    my_event_ids: [],
  }
  expect(
    await store.toggleReaction(
      event('$1', 100, { reactions: { [key]: tally } }),
      key,
    ),
  ).toBe(true)
  expect(
    await store.toggleReaction(
      event('$1', 100, {
        reactions: { [key]: { ...tally, me: true, my_event_ids: ['$mine'] } },
      }),
      key,
      'wave',
    ),
  ).toBe(true)
  expect(bodies).toEqual([
    { key, shortcode: 'wave' },
    { key: '👍' },
    { key, shortcode: 'wave' },
  ])
  expect(withdrawals).toEqual(['$mine'])
})
