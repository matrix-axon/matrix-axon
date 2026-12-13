import { signal } from '@preact/signals'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import { createApiClient } from '../api/client'
import { ROOM_DETAILS_CHANGED, type LiveFrame } from '../api/frames'
import { spaceDiscovery } from '../test/room-details'
import type { LiveConnection } from './live-connection'
import { createSpaceBrowseStore, type BrowseLink } from './space-browse'

const BASE_URL = 'http://axon.test'
const accountId = '6b53f7f0-0000-4000-8000-000000000001'
const roomId = '!root:hs'
const route = `${BASE_URL}/v1/accounts/:account/rooms/:root/space/browse`
const startedAt = Date.now()
const discovery = spaceDiscovery({
  state: 'idle',
  outcome: 'complete',
  support: 'supported',
  started_at: startedAt,
  pages: 1,
  rooms_cached: 3,
})
const edge = (child: string): BrowseLink => ({
  parent_room_id: roomId,
  child_room_id: child,
  joined: true,
  origin_ts: 0,
  suggested: false,
})

const server = setupServer()
const sessions: Array<ReturnType<typeof createSpaceBrowseStore>> = []
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  for (const session of sessions.splice(0)) session.close()
  server.resetHandlers()
  vi.useRealTimers()
})
afterAll(() => server.close())

function harness() {
  const listeners = new Set<(frame: LiveFrame) => void>()
  const reconnects = signal(0)
  const live: LiveConnection = {
    connection: signal('live'),
    reconnects,
    onRecovery: () => () => {},
    start() {},
    stop() {},
    subscribe(listener: (frame: LiveFrame) => void) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
  }
  const api = createApiClient(
    {
      getToken: () => 'test-token',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    },
    BASE_URL,
  )
  const browse = createSpaceBrowseStore(api, live)
  sessions.push(browse)
  return {
    browse,
    reconnects,
    emit(source: string, account = accountId, room = roomId) {
      for (const listener of listeners) {
        listener({
          type: ROOM_DETAILS_CHANGED,
          accountId: account,
          payload: { room_id: room, sources: [source] },
        })
      }
    },
  }
}

function deferred<T>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((complete) => {
    resolve = complete
  })
  return { promise, resolve }
}

function page(links: BrowseLink[], next_cursor: string | null = null) {
  return HttpResponse.json({ data: { links, next_cursor, discovery } })
}

it('rereads loaded pages when the matching invalidation arrives during a read', async () => {
  let revision = 'first'
  let posts = 0
  const reads: Array<string | null> = []
  const { promise: releaseRead, resolve: release } = deferred<void>()
  server.use(
    http.post(route, () => {
      posts += 1
      return HttpResponse.json({ data: discovery })
    }),
    http.get(route, async ({ request }) => {
      const cursor = new URL(request.url).searchParams.get('cursor')
      reads.push(cursor)
      const answer = page(
        [edge(`!${revision}-${cursor ?? '1'}:hs`)],
        cursor === null ? '2' : null,
      )
      if (reads.length === 3) await releaseRead
      return answer
    }),
  )
  const { browse, emit, reconnects } = harness()
  reconnects.value += 1
  emit('space_graph')
  expect(reads).toEqual([])
  browse.start({ accountId, roomId })
  await vi.waitFor(() => expect(browse.state.value?.nextCursor).toBe('2'))
  browse.loadMore()
  await vi.waitFor(() => expect(browse.state.value?.links).toHaveLength(2))
  emit('space_browse', 'another-account')
  emit('space_browse', accountId, '!other-root:hs')
  expect(browse.state.value?.busy).toBeNull()

  reconnects.value += 1
  await vi.waitFor(() => expect(reads).toHaveLength(3))
  revision = 'updated'
  emit('space_browse')
  emit('space_graph', accountId, '!any-room:hs')
  release()
  await vi.waitFor(() => {
    expect(browse.state.value?.links.map((link) => link.child_room_id)).toEqual(
      ['!updated-1:hs', '!updated-2:hs'],
    )
  })
  expect(reads).toEqual([null, '2', null, '2', null, '2'])
  expect(posts).toBe(1)
})

it('fences an outstanding read when the panel switches accounts', async () => {
  const { promise: held, resolve: release } = deferred<void>()
  const { promise: requested, resolve: arrived } = deferred<AbortSignal>()
  server.use(
    http.post(route, () => HttpResponse.json({ data: discovery })),
    http.get(route, async ({ params, request }) => {
      if (params.account === accountId) {
        arrived(request.signal)
        await held
        return page([edge('!old:hs')])
      }
      return page([edge('!current:hs')])
    }),
  )
  const { browse } = harness()
  browse.start({ accountId, roomId })
  const old = await requested
  browse.start({ accountId: 'other-account', roomId })
  expect(old.aborted).toBe(true)
  release()
  await vi.waitFor(() => {
    expect(browse.state.value?.target.accountId).toBe('other-account')
    expect(browse.state.value?.links).toEqual([edge('!current:hs')])
  })
})

it('removes expired links locally without scheduling another crawl', async () => {
  vi.useFakeTimers()
  const expiry = startedAt + 6 * 60 * 60 * 1000
  vi.setSystemTime(expiry - 1000)
  let requests = 0
  server.use(
    http.post(route, () => {
      requests += 1
      return HttpResponse.json({ data: discovery })
    }),
    http.get(route, () => {
      requests += 1
      return page([edge('!remote:hs')], 'next')
    }),
  )
  const { browse } = harness()
  browse.start({ accountId, roomId })
  await vi.waitFor(() => expect(browse.state.value?.links).toHaveLength(1))
  expect(browse.state.value?.nextCursor).toBe('next')
  await vi.advanceTimersByTimeAsync(1000)
  expect(browse.state.value?.links).toEqual([])
  expect(browse.state.value?.nextCursor).toBeNull()
  expect(requests).toBe(2)
})

it('retries a failed cache read without sending another browse request', async () => {
  let posts = 0
  let gets = 0
  server.use(
    http.post(route, () => {
      posts += 1
      return HttpResponse.json({ data: discovery })
    }),
    http.get(route, () => {
      gets += 1
      return gets === 1
        ? HttpResponse.json(
            { error: { code: 'unavailable', message: 'Try later' } },
            { status: 503 },
          )
        : page([edge('!remote:hs')])
    }),
  )
  const { browse } = harness()
  browse.start({ accountId, roomId })
  await vi.waitFor(() =>
    expect(browse.state.value?.error?.message).toBe('Try later'),
  )
  browse.retry()
  await vi.waitFor(() =>
    expect(browse.state.value?.links).toEqual([edge('!remote:hs')]),
  )
  expect(posts).toBe(1)
})

it('restarts at page one when a continuation crosses into a new crawl', async () => {
  let started_at = startedAt
  const reads: Array<string | null> = []
  server.use(
    http.post(route, () => HttpResponse.json({ data: discovery })),
    http.get(route, ({ request }) => {
      const cursor = new URL(request.url).searchParams.get('cursor')
      reads.push(cursor)
      return HttpResponse.json({
        data: {
          discovery: { ...discovery, started_at },
          links: [edge(started_at === startedAt ? '!old:hs' : '!new:hs')],
          next_cursor: started_at === startedAt ? 'old-cursor' : null,
        },
      })
    }),
  )
  const { browse } = harness()
  browse.start({ accountId, roomId })
  await vi.waitFor(() =>
    expect(browse.state.value?.nextCursor).toBe('old-cursor'),
  )
  started_at += 1000
  browse.loadMore()
  await vi.waitFor(() =>
    expect(browse.state.value?.links).toEqual([edge('!new:hs')]),
  )
  expect(reads).toEqual([null, 'old-cursor', null])
})

it('publishes a requested page before replaying it after an invalidation', async () => {
  const more = deferred<void>()
  const refresh = deferred<void>()
  const reads: Array<string | null> = []
  server.use(
    http.post(route, () => HttpResponse.json({ data: discovery })),
    http.get(route, async ({ request }) => {
      const cursor = new URL(request.url).searchParams.get('cursor')
      reads.push(cursor)
      if (reads.length === 2) await more.promise
      if (reads.length === 3) await refresh.promise
      return cursor === null
        ? page([edge('!first:hs')], 'more')
        : page([edge('!second:hs')])
    }),
  )
  const { browse, emit } = harness()
  browse.start({ accountId, roomId })
  try {
    await vi.waitFor(() => expect(browse.state.value?.nextCursor).toBe('more'))
    browse.loadMore()
    await vi.waitFor(() => expect(reads).toEqual([null, 'more']))
    emit('space_browse')
    more.resolve()
    await vi.waitFor(() => expect(reads).toEqual([null, 'more', null]))
    expect(browse.state.value?.links).toEqual([
      edge('!first:hs'),
      edge('!second:hs'),
    ])
    expect(browse.state.value?.busy).toBe('refresh')
    refresh.resolve()
    await vi.waitFor(() => expect(browse.state.value?.busy).toBeNull())
    expect(reads).toEqual([null, 'more', null, 'more'])
    expect(browse.state.value?.links).toEqual([
      edge('!first:hs'),
      edge('!second:hs'),
    ])
  } finally {
    more.resolve()
    refresh.resolve()
  }
})

it.each([false, true])(
  'checks route availability after a POST 404 (old server %s)',
  async (olderServer) => {
    const errorBody = {
      error: {
        code: 'not_found',
        message: 'This browse target is unavailable.',
      },
    }
    const limits: Array<string | null> = []
    server.use(
      http.post(route, () => HttpResponse.json(errorBody, { status: 404 })),
      http.get(route, ({ request }) => {
        limits.push(new URL(request.url).searchParams.get('limit'))
        return olderServer
          ? HttpResponse.json(errorBody, { status: 404 })
          : page([])
      }),
    )
    const { browse } = harness()
    browse.start({ accountId, roomId })
    await vi.waitFor(() => expect(browse.state.value?.busy).toBeNull())
    expect(limits).toEqual(['1'])
    expect(browse.state.value?.unsupported).toBe(olderServer)
    expect(browse.state.value?.error).toEqual(
      olderServer
        ? null
        : { operation: 'start', message: errorBody.error.message },
    )
  },
)
