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
import type { PollDto } from '../polls'
import { POLL_ACCOUNT, POLL_ROOM, pollDto } from '../test/polls'
import {
  createPollsStore,
  POLL_READ_RETRY_MAX_MS,
  POLL_READ_RETRY_MS,
  POLL_READ_SPACING_MS,
  pollKey,
  SENT_VOTE_MS,
  type PollRef,
} from './polls'

const BASE_URL = 'http://axon.test'
const REF: PollRef = {
  accountId: POLL_ACCOUNT,
  roomId: POLL_ROOM,
  eventId: '$poll',
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
beforeEach(() => vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] }))
afterEach(() => {
  vi.useRealTimers()
  server.resetHandlers()
})
afterAll(() => server.close())

function make(held = true) {
  const store = createPollsStore(
    createApiClient(
      {
        getToken: () => 'tok',
        onAuthFailure: () => {},
        LoginBootstrap: () => null,
      },
      BASE_URL,
    ),
  )
  const applied: (PollDto | null)[] = []
  const detach = store.attach({
    holdsPoll: () => held,
    applyPoll: (_, poll) => applied.push(poll),
  })
  return { store, applied, detach }
}

/** Serve poll reads that wait for `release`, so that a test can overlap them. */
function heldReads() {
  const waiting: (() => void)[] = []
  let asked = 0
  server.use(
    http.get(`${BASE_URL}/v1/accounts/:a/events/:e/poll`, async () => {
      asked += 1
      const voters = asked
      await new Promise<void>((resolve) => waiting.push(resolve))
      return HttpResponse.json({ data: pollDto({ voter_count: voters }) })
    }),
  )
  return {
    asked: () => asked,
    release: () => waiting.shift()!(),
    waiting: () => waiting.length,
  }
}

function serveReads(answer: () => Response) {
  let asked = 0
  server.use(
    http.get(`${BASE_URL}/v1/accounts/:a/events/:e/poll`, () => {
      asked += 1
      return answer()
    }),
  )
  return () => asked
}

describe('reading polls again', () => {
  it('reads at once, and once more for a burst that lands meanwhile', async () => {
    const reads = heldReads()
    const { store, applied } = make()
    store.changed(REF)
    await vi.waitFor(() => expect(reads.waiting()).toBe(1))
    for (let i = 0; i < 20; i += 1) store.changed(REF)
    reads.release()
    await vi.waitFor(() => expect(applied).toHaveLength(1))
    expect(reads.asked()).toBe(1)
    await vi.advanceTimersByTimeAsync(POLL_READ_SPACING_MS)
    await vi.waitFor(() => expect(reads.waiting()).toBe(1))
    reads.release()
    await vi.waitFor(() => expect(applied).toHaveLength(2))
    await vi.advanceTimersByTimeAsync(POLL_READ_SPACING_MS * 4)
    expect(reads.asked()).toBe(2)
    expect(applied.at(-1)?.voter_count).toBe(2)
  })

  it('does not read a poll that nothing shows', async () => {
    const asked = serveReads(() => HttpResponse.json({ data: pollDto() }))
    make(false).store.changed(REF)
    const detached = make()
    detached.detach()
    detached.store.changed(REF)
    await vi.advanceTimersByTimeAsync(POLL_READ_RETRY_MS)
    expect(asked()).toBe(0)
  })

  it('takes a 404 as a poll that is gone', async () => {
    serveReads(() =>
      HttpResponse.json({ error: { code: 'not_found' } }, { status: 404 }),
    )
    const { store, applied } = make()
    store.changed(REF)
    await vi.waitFor(() => expect(applied).toEqual([null]))
  })

  /** Let a request settle, then pass `ms` of the store's own timers. */
  const pass = async (ms: number) => {
    await vi.waitFor(() => expect(vi.getTimerCount()).toBeGreaterThan(0))
    await vi.advanceTimersByTimeAsync(ms)
  }
  const down = () => new HttpResponse(null, { status: 503 })

  it('retries a failed read, less and less often, until one succeeds', async () => {
    const step = 250
    let clock = 0
    const at: number[] = []
    serveReads(() => {
      at.push(clock)
      return at.length < 8 ? down() : HttpResponse.json({ data: pollDto() })
    })
    const { store, applied } = make()
    store.changed(REF)
    while (applied.length === 0 && clock < 400_000) {
      // Real time for the request, then the store's own.
      for (let i = 0; i < 5; i += 1)
        await new Promise((resolve) => setImmediate(resolve))
      await vi.advanceTimersByTimeAsync(step)
      clock += step
    }
    expect(applied).toHaveLength(1)
    const waits = at.slice(1).map((time, i) => (time - at[i]) / 1000)
    expect(waits.map(Math.round)).toEqual([5, 10, 20, 40, 60, 60, 60])
    expect(vi.getTimerCount()).toBe(0)
  })

  it('does not wait out the retry when the poll changes again', async () => {
    const asked = serveReads(down)
    const { store } = make()
    store.changed(REF)
    await pass(POLL_READ_RETRY_MS)
    await vi.waitFor(() => expect(asked()).toBe(2))
    await vi.waitFor(() => expect(vi.getTimerCount()).toBe(1))
    store.changed(REF)
    await pass(POLL_READ_SPACING_MS)
    await vi.waitFor(() => expect(asked()).toBe(3))
  })

  it('stops retrying once nothing shows the poll, or at sign-out', async () => {
    const asked = serveReads(down)
    const left = make()
    left.store.changed(REF)
    await vi.waitFor(() => expect(vi.getTimerCount()).toBe(1))
    left.detach()
    await vi.advanceTimersByTimeAsync(POLL_READ_RETRY_MAX_MS)
    expect(vi.getTimerCount()).toBe(0)
    const signedOut = make()
    signedOut.store.changed(REF)
    await vi.waitFor(() => expect(vi.getTimerCount()).toBe(1))
    signedOut.store.reset()
    expect(vi.getTimerCount()).toBe(0)
    await vi.advanceTimersByTimeAsync(POLL_READ_RETRY_MAX_MS)
    expect(asked()).toBe(2)
  })

  it('does not repeat a read the server refused', async () => {
    const asked = serveReads(() => new HttpResponse(null, { status: 403 }))
    const { store, applied } = make()
    store.changed(REF)
    await vi.waitFor(() => expect(asked()).toBe(1))
    await new Promise((resolve) => setImmediate(resolve))
    await vi.advanceTimersByTimeAsync(POLL_READ_RETRY_MAX_MS)
    expect(asked()).toBe(1)
    expect(applied).toEqual([])
  })

  it('applies nothing read before a sign-out', async () => {
    const reads = heldReads()
    const { store, applied } = make()
    store.changed(REF)
    await vi.waitFor(() => expect(reads.waiting()).toBe(1))
    store.reset()
    reads.release()
    await vi.advanceTimersByTimeAsync(POLL_READ_SPACING_MS)
    await new Promise((resolve) => setImmediate(resolve))
    expect(applied).toEqual([])
  })

  it('knows whether a poll changed since a mark, however long ago', () => {
    const { store } = make(false)
    const before = store.mark()
    store.changed(REF)
    const after = store.mark()
    expect(store.changedSince(REF, before)).toBe(true)
    expect(store.changedSince(REF, after)).toBe(false)
    // Enough other polls that this one is no longer remembered by name.
    for (let i = 0; i < 300; i += 1)
      store.changed({ ...REF, eventId: `$other-${i}` })
    expect(store.changedSince(REF, before)).toBe(true)
    expect(store.changedSince(REF, store.mark())).toBe(false)
  })
})

describe('voting', () => {
  type Body = { answer_ids: string[]; txn_id: string }

  function serveVotes(answer: () => Response | Promise<Response>) {
    const bodies: Body[] = []
    server.use(
      http.post(
        `${BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/votes`,
        async ({ request }) => {
          bodies.push((await request.json()) as Body)
          return answer()
        },
      ),
    )
    return bodies
  }
  const vote = (store: ReturnType<typeof make>['store']) =>
    store.votes.value.get(pollKey(REF))
  const sent = () => HttpResponse.json({ data: { event_id: '$vote' } })

  it('sends one vote at a time and forgets it after a while', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    const bodies = serveVotes(sent)
    const { store, applied } = make()
    const first = store.vote(REF, ['red'], [])
    expect(vote(store)).toMatchObject({ phase: 'sending', answers: ['red'] })
    await store.vote(REF, ['blue'], [])
    await first
    expect(bodies.map((body) => body.answer_ids)).toEqual([['red']])
    expect(vote(store)?.phase).toBe('sent')
    await vi.waitFor(() => expect(applied).toHaveLength(1))
    await vi.advanceTimersByTimeAsync(SENT_VOTE_MS)
    expect(vote(store)).toBeUndefined()
  })

  it('retries the same vote under its transaction id, a new one under its own', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    const bodies = serveVotes(() =>
      HttpResponse.json(
        { error: { code: 'internal', message: 'no' } },
        { status: 502 },
      ),
    )
    const { store } = make()
    await store.vote(REF, ['red'], [])
    expect(vote(store)?.phase).toBe('failed')
    expect(vote(store)?.message).toContain('may not have been sent')
    await store.vote(REF, ['red'], [])
    await store.vote(REF, ['blue'], [])
    expect(bodies[1].txn_id).toBe(bodies[0].txn_id)
    expect(bodies[2].txn_id).not.toBe(bodies[0].txn_id)
    store.dismissVote(REF)
    expect(vote(store)).toBeUndefined()
  })

  it('says that the poll ended, and reads it again', async () => {
    const asked = serveReads(() => HttpResponse.json({ data: pollDto() }))
    serveVotes(() =>
      HttpResponse.json(
        { error: { code: 'poll_closed', message: 'closed' } },
        { status: 409 },
      ),
    )
    const { store } = make()
    await store.vote(REF, ['red'], [])
    expect(vote(store)?.message).toBe(
      'The poll has ended, so your vote was not sent.',
    )
    await vi.waitFor(() => expect(asked()).toBe(1))
  })

  it('keeps a trust refusal for the recovery controls', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    serveVotes(() =>
      HttpResponse.json(
        { error: { code: 'cross_signing_not_set_up', message: 'x' } },
        { status: 409 },
      ),
    )
    const { store } = make()
    await store.vote(REF, [], [])
    expect(vote(store)?.trustFailure).toBeDefined()
  })

  describe('one that failed', () => {
    const refused = () =>
      HttpResponse.json(
        { error: { code: 'internal', message: 'no' } },
        { status: 502 },
      )
    /** A store whose server refuses votes and shows `mine.now` in each read. */
    async function failed(
      answers: string[],
      current: string[],
      firstRead = current,
    ) {
      const mine = { now: firstRead }
      serveReads(() =>
        HttpResponse.json({ data: pollDto({ my_answers: mine.now }) }),
      )
      serveVotes(refused)
      const { store, applied } = make()
      await store.vote(REF, answers, current)
      await vi.waitFor(() => expect(applied).toHaveLength(1))
      const read = async (shown: string[]) => {
        mine.now = shown
        const before = applied.length
        store.changed(REF)
        await vi.waitFor(async () => {
          await vi.advanceTimersByTimeAsync(POLL_READ_SPACING_MS)
          expect(applied.length).toBeGreaterThan(before)
        })
      }
      return { store, read }
    }

    it('is kept while the server shows what it showed before', async () => {
      // A vote for red has not synced, so the server shows none. Its removal
      // fails, and "none" does not mean that it worked.
      const { store, read } = await failed([], [])
      expect(vote(store)?.phase).toBe('failed')
      await read([])
      expect(vote(store)?.phase).toBe('failed')
      await read(['red'])
      expect(vote(store)?.phase).toBe('failed')
      await read([])
      expect(vote(store)).toBeUndefined()
    })

    it('is forgotten for good once a read shows that it arrived', async () => {
      const { store, read } = await failed(['red'], [])
      expect(vote(store)?.phase).toBe('failed')
      await read(['red'])
      expect(vote(store)).toBeUndefined()
      // From another device, much later.
      await read(['blue'])
      expect(vote(store)).toBeUndefined()
    })

    it('is forgotten when the first read already shows it', async () => {
      const { store } = await failed(['red'], [], ['red'])
      await vi.waitFor(() => expect(vote(store)).toBeUndefined())
    })

    it('is forgotten when a timeline page shows that it arrived', async () => {
      const { store } = await failed(['red'], [])
      store.seen(REF, [])
      expect(vote(store)?.phase).toBe('failed')
      store.seen(REF, ['red'])
      expect(vote(store)).toBeUndefined()
    })
  })

  it('forgets votes at sign-out, a vote in flight included', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    serveVotes(sent)
    const { store } = make()
    const sending = store.vote(REF, ['red'], [])
    store.reset()
    await sending
    expect(vote(store)).toBeUndefined()
  })
})

describe('ending a poll', () => {
  const ending = (store: ReturnType<typeof make>['store']) =>
    store.endings.value.get(pollKey(REF))
  const closed = pollDto({ closed_at: 2000, end_event_id: '$end' })

  function serveEnds(answer: () => Response) {
    const transactions: string[] = []
    server.use(
      http.post(
        `${BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/end`,
        async ({ request }) => {
          const body = (await request.json()) as { txn_id: string }
          transactions.push(body.txn_id)
          return answer()
        },
      ),
    )
    return transactions
  }
  const refuse = (status: number, code: string) =>
    HttpResponse.json({ error: { code, message: 'no luck' } }, { status })

  it('says it is ending until a read shows the poll closed', async () => {
    let now = pollDto()
    serveReads(() => HttpResponse.json({ data: now }))
    const sent = serveEnds(() =>
      HttpResponse.json({ data: { event_id: '$end' } }),
    )
    const { store, applied } = make()
    const ends = [store.end(REF), store.end(REF)]
    expect(ending(store)?.phase).toBe('sending')
    await Promise.all(ends)
    expect(sent).toHaveLength(1)
    await vi.waitFor(() => expect(applied).toHaveLength(1))
    expect(ending(store)?.phase).toBe('sent')
    now = closed
    store.changed(REF)
    await vi.waitFor(async () => {
      await vi.advanceTimersByTimeAsync(POLL_READ_SPACING_MS)
      expect(ending(store)).toBeUndefined()
    })
  })

  it('stops saying so when the poll stays open', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    serveEnds(() => HttpResponse.json({ data: { event_id: '$end' } }))
    const { store } = make()
    await store.end(REF)
    expect(ending(store)?.phase).toBe('sent')
    await vi.advanceTimersByTimeAsync(SENT_VOTE_MS)
    expect(ending(store)).toBeUndefined()
  })

  it('retries under the same transaction, and can be dismissed', async () => {
    serveReads(() => HttpResponse.json({ data: pollDto() }))
    const sent = serveEnds(() => refuse(504, 'upstream_timeout'))
    const { store } = make()
    await store.end(REF)
    expect(ending(store)).toMatchObject({
      phase: 'failed',
      message: 'The end of the poll may not have been sent: no luck',
    })
    await store.end(REF)
    expect(sent[1]).toBe(sent[0])
    store.dismissEnd(REF)
    expect(ending(store)).toBeUndefined()
  })

  it('forgets a failure once the poll turns out to be closed', async () => {
    serveReads(() => HttpResponse.json({ data: closed }))
    serveEnds(() => refuse(409, 'poll_closed'))
    const { store, applied } = make()
    await store.end(REF)
    await vi.waitFor(() => expect(applied).toEqual([closed]))
    expect(ending(store)).toBeUndefined()
  })

  it('forgets an end in flight at sign-out', async () => {
    serveEnds(() => refuse(500, 'internal'))
    const { store } = make()
    const end = store.end(REF)
    store.reset()
    await end
    expect(ending(store)).toBeUndefined()
  })
})
