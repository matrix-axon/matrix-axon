import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { vi } from 'vitest'
import { createApiClient } from '../api/client'
import { createMediaService } from '../media/media-service'
import type { PollDto } from '../polls'
import {
  closedPollDto,
  POLL_ACCOUNT,
  POLL_ROOM,
  pollDto,
  pollEnd,
  pollStart,
} from '../test/polls'
import { createPollsStore } from './polls'
import { createTimelineStore, type EventDto } from './timeline'

const BASE_URL = 'http://axon.test'
const REF = { accountId: POLL_ACCOUNT, roomId: POLL_ROOM, eventId: '$poll' }

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

/** A timeline over `page`, with the server's answer to a poll read in `poll`. */
async function make(
  page: EventDto[],
  options: { threadRoot?: string; poll?: PollDto | null } = {},
) {
  const state = {
    poll: options.poll ?? null,
    page,
    reads: 0,
    /** How many poll reads to fail first. */
    failReads: 0,
    /** Resolved before a page is answered. */
    pageGate: Promise.resolve(),
    failPages: false,
  }
  server.use(
    http.get(`${BASE_URL}/v1/accounts/:a/rooms/:r/timeline`, async () => {
      await state.pageGate
      if (state.failPages) return new HttpResponse(null, { status: 503 })
      return HttpResponse.json({
        data: { events: state.page, next_cursor: null },
      })
    }),
    http.get(`${BASE_URL}/v1/accounts/:a/rooms/:r/threads/:t/timeline`, () =>
      HttpResponse.json({ data: { events: state.page, next_cursor: null } }),
    ),
    http.get(`${BASE_URL}/v1/accounts/:a/events/:e/poll`, () => {
      state.reads += 1
      if (state.failReads > 0) {
        state.failReads -= 1
        return new HttpResponse(null, { status: 503 })
      }
      return state.poll === null
        ? HttpResponse.json({ error: { code: 'not_found' } }, { status: 404 })
        : HttpResponse.json({ data: state.poll })
    }),
  )
  const auth = {
    getToken: () => 'tok',
    onAuthFailure: () => {},
    LoginBootstrap: () => null,
  }
  const api = createApiClient(auth, BASE_URL)
  const polls = createPollsStore(api)
  const store = createTimelineStore(
    api,
    createMediaService({ auth, baseUrl: BASE_URL }),
    POLL_ACCOUNT,
    POLL_ROOM,
    options.threadRoot,
    undefined,
    undefined,
    polls,
  )
  polls.attach({
    holdsPoll: (ref) => store.holdsPoll(ref.eventId),
    applyPoll: (ref, poll) => store.applyPoll(ref.eventId, poll),
  })
  await store.loadLatest()
  const row = (id: string) =>
    store.events.value.find((event) => event.event_id === id)
  return { store, polls, state, row }
}

const settled = () => new Promise((resolve) => setTimeout(resolve, 30))

describe('polls in a room timeline', () => {
  it('puts a changed result on its rows', async () => {
    const { polls, row } = await make([pollStart({ poll: pollDto() })], {
      poll: pollDto({ voter_count: 5 }),
    })
    polls.changed(REF)
    await vi.waitFor(() => expect(row('$poll')?.poll?.voter_count).toBe(5))
  })

  it('keeps the poll when a live frame replaces the start', async () => {
    const { store, row } = await make([pollStart({ poll: pollDto() })], {
      poll: pollDto({ question: 'Which colour?' }),
    })
    store.ingestLive(pollStart({ edited: true }))
    expect(row('$poll')?.poll?.question).toBe('Which color?')
    await vi.waitFor(() =>
      expect(row('$poll')?.poll?.question).toBe('Which colour?'),
    )
  })

  it('reads the poll of a start that arrives live', async () => {
    const { store, row } = await make([], { poll: pollDto() })
    store.ingestLive(pollStart())
    expect(row('$poll')).toBeDefined()
    await vi.waitFor(() => expect(row('$poll')?.poll).toBeTruthy())
  })

  it('holds a live end back until a read confirms it', async () => {
    const { store, row } = await make([pollStart({ poll: pollDto() })], {
      poll: closedPollDto(),
    })
    store.ingestLive(pollEnd())
    expect(row('$end')?.pollPending).toBe(true)
    await vi.waitFor(() => expect(row('$end')?.poll?.end_event_id).toBe('$end'))
    expect(row('$end')?.pollPending).toBeUndefined()
    expect(row('$poll')?.poll?.closed_at).toBe(2000)
  })

  it('confirms a live end even after several failed reads', async () => {
    const { store, state, row } = await make([pollStart({ poll: pollDto() })], {
      poll: closedPollDto(),
    })
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      state.failReads = 3
      store.ingestLive(pollEnd())
      expect(row('$end')?.pollPending).toBe(true)
      for (let i = 0; i < 200 && row('$end')?.pollPending; i += 1) {
        await new Promise((resolve) => setImmediate(resolve))
        await vi.advanceTimersByTimeAsync(1000)
      }
      expect(row('$end')?.poll?.end_event_id).toBe('$end')
      expect(row('$end')?.pollPending).toBeUndefined()
      expect(state.reads).toBe(4)
    } finally {
      vi.useRealTimers()
    }
  })

  it('never makes a row of a vote, and removes one that decrypts to it', async () => {
    const secret = pollStart({
      event_id: '$vote',
      type: 'm.room.encrypted',
      body: null,
      content: null,
    })
    const { store, row } = await make([secret])
    const vote = pollStart({
      event_id: '$vote',
      type: 'org.matrix.msc3381.poll.response',
    })
    expect(row('$vote')).toBeDefined()
    store.ingestLive(vote)
    store.ingestLive({ ...vote, event_id: '$vote-2' })
    expect(store.events.value).toEqual([])
  })

  it('reads again a poll that changed while its page was on the way', async () => {
    const made = await make([pollStart({ poll: pollDto() })], {
      poll: pollDto({ voter_count: 5 }),
    })
    let answer = () => {}
    made.state.pageGate = new Promise((resolve) => (answer = resolve))
    const loading = made.store.loadLatest()
    made.polls.changed(REF)
    await vi.waitFor(() => expect(made.row('$poll')?.poll?.voter_count).toBe(5))
    // The page was counted before the change, and lands after the new result.
    answer()
    await loading
    await vi.waitFor(() => expect(made.state.reads).toBe(2))
    await vi.waitFor(() => expect(made.row('$poll')?.poll?.voter_count).toBe(5))
  })

  it('reads older polls again when it catches up', async () => {
    const later = pollStart({
      event_id: '$later',
      type: 'm.room.message',
      origin_ts: 3000,
      arrival_order: 3000,
    })
    const made = await make([later, pollStart({ poll: pollDto() })], {
      poll: closedPollDto(),
    })
    // The newest page no longer reaches the poll.
    made.state.page = [later]
    await made.store.loadLatest()
    await vi.waitFor(() =>
      expect(made.row('$poll')?.poll?.end_event_id).toBe('$end'),
    )
  })

  const message = (overrides: Record<string, unknown> = {}) =>
    pollStart({
      event_id: '$later',
      type: 'm.room.message',
      origin_ts: 3000,
      arrival_order: 3000,
      ...overrides,
    })

  it('reads its polls again when the newest page fails to load', async () => {
    const { store, state, row } = await make([pollStart({ poll: pollDto() })], {
      poll: closedPollDto(),
    })
    state.failPages = true
    expect(await store.loadLatest()).toBe('failed')
    await vi.waitFor(() =>
      expect(row('$poll')?.poll?.end_event_id).toBe('$end'),
    )
  })

  it('reads its polls again when the reader is far back in history', async () => {
    const { store, state, row } = await make([message()], {
      poll: closedPollDto(),
    })
    state.page = [pollStart({ poll: pollDto() })]
    await store.jumpTo(1000)
    expect(row('$poll')?.poll?.closed_at).toBeNull()
    state.page = [message()]
    expect(await store.loadLatest()).toBe('declined')
    await vi.waitFor(() =>
      expect(row('$poll')?.poll?.end_event_id).toBe('$end'),
    )
    expect(state.reads).toBe(1)
  })

  it('reads a quoted poll again when it catches up', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts/:a/events/:e`, () =>
        HttpResponse.json({ data: pollStart({ poll: pollDto() }) }),
      ),
    )
    const reply = message({
      relates_to: { 'm.in_reply_to': { event_id: '$poll' } },
    })
    const { store } = await make([reply], { poll: closedPollDto() })
    const quoted = () => store.replyTargets.value.get('$poll')
    await vi.waitFor(() => expect(quoted()?.poll?.closed_at).toBeNull())
    await store.loadLatest()
    await vi.waitFor(() => expect(quoted()?.poll?.end_event_id).toBe('$end'))
  })

  it('reads a quoted poll again when the newest page replaces the rest', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/accounts/:a/events/:e`, () =>
        HttpResponse.json({ data: pollStart({ poll: pollDto() }) }),
      ),
    )
    const relates_to = { 'm.in_reply_to': { event_id: '$poll' } }
    const { store, state } = await make([message({ relates_to })], {
      poll: closedPollDto(),
    })
    const quoted = () => store.replyTargets.value.get('$poll')
    await vi.waitFor(() => expect(quoted()?.poll?.closed_at).toBeNull())
    state.page = [message({ event_id: '$next', origin_ts: 4000, relates_to })]
    await store.loadLatest()
    expect(store.events.value.map((e) => e.event_id)).toEqual(['$next'])
    await vi.waitFor(() => expect(quoted()?.poll?.end_event_id).toBe('$end'))
  })

  it('reads its polls again when a jump was under way at the reconnect', async () => {
    const { store, state, row } = await make([message()], {
      poll: closedPollDto(),
    })
    state.page = [pollStart({ poll: pollDto() })]
    const jump = store.jumpTo(1000)
    const recovered = store.loadLatest({
      reason: 'reconnect',
      signal: new AbortController().signal,
    })
    await jump
    expect(await recovered).toBe('declined')
    await vi.waitFor(() =>
      expect(row('$poll')?.poll?.end_event_id).toBe('$end'),
    )
  })

  it('settles a failed vote from a page that shows it', async () => {
    server.use(
      http.post(
        `${BASE_URL}/v1/accounts/:a/rooms/:r/polls/:e/votes`,
        () => new HttpResponse(null, { status: 502 }),
      ),
    )
    const { store, polls, state } = await make(
      [pollStart({ poll: pollDto() })],
      { poll: pollDto() },
    )
    await polls.vote(REF, ['red'], [])
    await vi.waitFor(() => expect(state.reads).toBe(1))
    await settled()
    expect(polls.votes.value.size).toBe(1)
    state.page = [pollStart({ poll: pollDto({ my_answers: ['red'] }) })]
    await store.loadLatest()
    expect(polls.votes.value.size).toBe(0)
    expect(state.reads).toBe(1)
  })

  it('does not read a poll that the newest page brought', async () => {
    const { store, state } = await make([pollStart({ poll: pollDto() })])
    await store.loadLatest()
    await settled()
    expect(state.reads).toBe(0)
  })
})

describe('polls in a thread', () => {
  it('takes the end of its own poll once confirmed', async () => {
    const poll = pollStart({
      relates_to: { rel_type: 'm.thread', event_id: '$root' },
      poll: pollDto({ thread_root: '$root' }),
    })
    const { store, row } = await make([poll], {
      threadRoot: '$root',
      poll: closedPollDto({ thread_root: '$root' }),
    })
    store.ingestLive(pollEnd())
    expect(row('$end')).toBeUndefined()
    await vi.waitFor(() => expect(row('$end')).toBeDefined())
  })

  it('leaves out the end of a poll elsewhere, and one that closed nothing', async () => {
    const { store, state, polls } = await make([], {
      threadRoot: '$root',
      poll: pollDto(),
    })
    store.ingestLive(pollEnd())
    await vi.waitFor(() => expect(state.reads).toBe(1))
    await settled()
    expect(store.events.value).toEqual([])
    expect(store.holdsPoll('$poll')).toBe(false)

    state.poll = pollDto({ thread_root: '$root' })
    store.ingestLive(pollEnd())
    await vi.waitFor(() => expect(state.reads).toBe(2))
    await settled()
    expect(store.events.value).toEqual([])
    // It can still count later, as when an earlier end is deleted.
    state.poll = closedPollDto({ thread_root: '$root' })
    polls.changed(REF)
    await vi.waitFor(() => expect(store.events.value).toHaveLength(1))
  })
})
