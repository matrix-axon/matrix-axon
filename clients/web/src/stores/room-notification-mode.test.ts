import { signal } from '@preact/signals'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import { createApiClient } from '../api/client'
import { NOTIFICATION_SETTINGS_CHANGED, type LiveFrame } from '../api/frames'
import type { LiveConnection } from './live-connection'
import {
  createRoomNotificationModeStore,
  NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
  roomNotificationKey,
  type RoomNotificationModeDto,
  type RoomNotificationSetting,
} from './room-notification-mode'

const BASE_URL = 'http://axon.test'
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const OTHER = '6b53f7f0-0000-4000-8000-000000000002'
const ROOM = '!room:hs'
const NEXT = '!next:hs'

const server = setupServer()
const disposers: Array<() => void> = []
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose()
  server.resetHandlers()
})
afterAll(() => server.close())

function modeFor(setting: RoomNotificationSetting): RoomNotificationModeDto {
  return {
    mode: setting,
    effective_mode: setting === 'default' ? 'all' : setting,
  }
}

/**
 * A homeserver whose rooms keep the mode last written. Reads and writes can
 * be held open, so a test can decide the order in which answers land.
 */
function harness() {
  const modes = new Map<string, RoomNotificationSetting>()
  const calls: Array<{ method: 'GET' | 'PUT'; roomId: string }> = []
  const held: Array<() => void> = []
  let holding = false
  let failWrite: { status: number; code: string; landed: boolean } | null = null
  const answer = (roomId: string) =>
    HttpResponse.json({ data: modeFor(modes.get(roomId) ?? 'default') })
  const later = (body: () => Response): Response | Promise<Response> =>
    holding
      ? new Promise<Response>((resolve) => held.push(() => resolve(body())))
      : body()
  const path = `${BASE_URL}/v1/accounts/:account/rooms/:roomId/notification-mode`
  server.use(
    http.get(path, ({ params }) => {
      const roomId = decodeURIComponent(String(params.roomId))
      calls.push({ method: 'GET', roomId })
      // Answers with the mode as it is when the read is released.
      return later(() => answer(roomId))
    }),
    http.put(path, async ({ params, request }) => {
      const roomId = decodeURIComponent(String(params.roomId))
      const { mode } = (await request.json()) as {
        mode: RoomNotificationSetting
      }
      calls.push({ method: 'PUT', roomId })
      if (failWrite !== null) {
        const { status, code, landed } = failWrite
        // A `502` or `504` can come back for a write the homeserver kept.
        if (landed) modes.set(roomId, mode)
        return later(() =>
          HttpResponse.json(
            { error: { code, message: `${code} happened` } },
            { status },
          ),
        )
      }
      modes.set(roomId, mode)
      const written = modeFor(mode)
      return later(() => HttpResponse.json({ data: written }))
    }),
  )
  const listeners = new Set<(frame: LiveFrame) => void>()
  const reconnects = signal(0)
  const live = {
    reconnects,
    subscribe(listener: (frame: LiveFrame) => void) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
  } as unknown as LiveConnection
  const api = createApiClient(
    {
      getToken: () => 'tok-test',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    },
    BASE_URL,
  )
  const store = createRoomNotificationModeStore(api, live)
  disposers.push(() => store.dispose())
  return {
    store,
    modes,
    calls,
    reads: (roomId = ROOM) =>
      calls.filter((call) => call.method === 'GET' && call.roomId === roomId)
        .length,
    frame: (accountId = ACCOUNT) => {
      for (const listener of listeners) {
        listener({
          type: NOTIFICATION_SETTINGS_CHANGED,
          accountId,
          payload: {},
        })
      }
    },
    reconnects,
    hold: () => {
      holding = true
    },
    release: () => {
      holding = false
      for (const resolve of held.splice(0)) resolve()
    },
    releaseOne: (index: number) => {
      const [resolve] = held.splice(index, 1)
      resolve()
    },
    heldCount: () => held.length,
    failWrites: (status: number, code: string, landed = false) => {
      failWrite = { status, code, landed }
    },
  }
}

it('reads the shown room and reports its mode', async () => {
  const h = harness()
  h.modes.set(ROOM, 'mentions_and_keywords')
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  expect(h.store.state.value.key).toBe(roomNotificationKey(ACCOUNT, ROOM))
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mentions_and_keywords')),
  )
  expect(h.store.state.value.error).toBeNull()
})

it('re-reads on a frame for the shown account only', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  expect(h.reads()).toBe(1)

  h.frame(OTHER)
  h.modes.set(ROOM, 'mute')
  h.frame(ACCOUNT)
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mute')),
  )
  expect(h.reads()).toBe(2)
})

it('re-reads after a reconnect, because frames drop while the socket is down', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.reads()).toBe(1))
  h.modes.set(ROOM, 'mute')
  h.reconnects.value += 1
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mute')),
  )
})

it('stops reading when nothing is shown', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.reads()).toBe(1))
  h.store.show(null)
  h.frame()
  h.reconnects.value += 1
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.reads()).toBe(1)
  expect(h.store.state.value.key).toBeNull()
})

it("drops a previous room's late answer after a switch", async () => {
  const h = harness()
  h.modes.set(ROOM, 'mute')
  h.hold()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.store.show({ accountId: ACCOUNT, roomId: NEXT })
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.release()
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('default')),
  )
  expect(h.store.state.value.key).toBe(roomNotificationKey(ACCOUNT, NEXT))
})

it("shows a write's answer and clears the saving marker", async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.hold()
  const write = h.store.set(ACCOUNT, ROOM, 'mute')
  expect(h.store.state.value.saving).toBe('mute')
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  h.release()
  const result = await write
  expect(result).toEqual({ ok: true, value: modeFor('mute') })
  expect(h.store.state.value.saving).toBeNull()
  expect(h.store.state.value.value).toEqual(modeFor('mute'))
})

it('lets a read started after a write win over the write', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.hold()
  const write = h.store.set(ACCOUNT, ROOM, 'mute')
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // Element changes the room again; its frame starts a newer read.
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.modes.set(ROOM, 'all')
  h.releaseOne(1)
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('all')),
  )
  h.release()
  await write
  // The write's older answer does not overwrite the newer read.
  expect(h.store.state.value.value).toEqual(modeFor('all'))
})

it("leaves a write's answer alone when the caller's own read starts after it", async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.hold()
  const write = h.store.set(ACCOUNT, ROOM, 'mute')
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The room menu or `/unmute` asks about the room the panel is saving.
  const read = h.store.read(ACCOUNT, ROOM)
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.modes.set(ROOM, 'default')
  h.releaseOne(1)
  expect(await read).toEqual({ ok: true, value: modeFor('default') })
  h.release()
  await write
  expect(h.store.state.value.value).toEqual(modeFor('mute'))
})

it('writes a room that is not shown without touching the shown state', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  const result = await h.store.set(ACCOUNT, NEXT, 'mute')
  expect(result.ok).toBe(true)
  expect(h.store.state.value.value).toEqual(modeFor('default'))
  expect(h.store.state.value.saving).toBeNull()
})

it('reports a 409 as possibly landed and reads the mode again', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.reads()).toBe(1))
  h.failWrites(409, 'push_rules_changed')
  const result = await h.store.set(ACCOUNT, ROOM, 'mute')
  expect(result.ok).toBe(false)
  expect(h.store.state.value.saveError).toMatch(
    /changed while saving\. Check the current mode/,
  )
  expect(h.store.state.value.saving).toBeNull()
  await vi.waitFor(() => expect(h.reads()).toBe(2))
})

it("clears a failed write's error when the read back finds it landed", async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.failWrites(502, 'upstream', true)
  expect((await h.store.set(ACCOUNT, ROOM, 'mute')).ok).toBe(false)
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mute')),
  )
  expect(h.store.state.value.saveError).toBeNull()
})

it('keeps the error when the read back finds the old mode', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.failWrites(502, 'upstream')
  await h.store.set(ACCOUNT, ROOM, 'mute')
  await vi.waitFor(() => expect(h.reads()).toBe(2))
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('default')),
  )
  expect(h.store.state.value.saveError).toBe(
    'Could not change notifications: upstream happened',
  )
})

it('does not show a failed write over a read that started after it', async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.failWrites(502, 'upstream', true)
  h.hold()
  const write = h.store.set(ACCOUNT, ROOM, 'mute')
  await vi.waitFor(() => expect(h.heldCount()).toBe(1))
  // The write landed and its frame starts a read before the 502 returns.
  h.frame()
  await vi.waitFor(() => expect(h.heldCount()).toBe(2))
  h.releaseOne(1)
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mute')),
  )
  h.release()
  expect((await write).ok).toBe(false)
  expect(h.store.state.value.saveError).toBeNull()
  expect(h.reads()).toBe(2)
})

it("lets a change made elsewhere clear an older write's error", async () => {
  const h = harness()
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.value).not.toBeNull())
  h.failWrites(502, 'upstream')
  await h.store.set(ACCOUNT, ROOM, 'mute')
  await vi.waitFor(() => expect(h.reads()).toBe(2))
  expect(h.store.state.value.saveError).not.toBeNull()

  h.modes.set(ROOM, 'all')
  h.frame()
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('all')),
  )
  expect(h.store.state.value.saveError).toBeNull()
})

it('names the server message for any other failed write', async () => {
  const h = harness()
  h.failWrites(400, 'not_joined')
  const result = await h.store.set(ACCOUNT, ROOM, 'mute')
  expect(result).toEqual({
    ok: false,
    message: 'Could not change notifications: not_joined happened',
  })
})

it('reports a server without the route as needing an update, not as a failure', async () => {
  const h = harness()
  const path = `${BASE_URL}/v1/accounts/:account/rooms/:roomId/notification-mode`
  let upgraded = false
  const missing = () =>
    HttpResponse.json(
      { error: { code: 'not_found', message: 'route not found' } },
      { status: 404 },
    )
  server.use(
    http.get(path, () =>
      upgraded ? HttpResponse.json({ data: modeFor('mute') }) : missing(),
    ),
    http.put(path, missing),
  )
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() => expect(h.store.state.value.unsupported).toBe(true))
  expect(h.store.state.value.error).toBeNull()
  expect(await h.store.set(ACCOUNT, ROOM, 'mute')).toEqual({
    ok: false,
    message: NOTIFICATION_MODE_UNSUPPORTED_MESSAGE,
    unsupported: true,
  })

  // A write that works proves the route exists, before any reconnect.
  server.use(http.put(path, () => HttpResponse.json({ data: modeFor('all') })))
  expect((await h.store.set(ACCOUNT, ROOM, 'all')).ok).toBe(true)
  expect(h.store.state.value.unsupported).toBe(false)
  expect(h.store.state.value.value).toEqual(modeFor('all'))
  server.use(http.put(path, missing))

  // An upgrade shows as a reconnect.
  upgraded = true
  h.reconnects.value += 1
  await vi.waitFor(() =>
    expect(h.store.state.value.value).toEqual(modeFor('mute')),
  )
  expect(h.store.state.value.unsupported).toBe(false)
})

it('reports a room the server does not know as an ordinary failure', async () => {
  const h = harness()
  server.use(
    http.get(
      `${BASE_URL}/v1/accounts/:account/rooms/:roomId/notification-mode`,
      () =>
        HttpResponse.json(
          { error: { code: 'not_found', message: 'room not found' } },
          { status: 404 },
        ),
    ),
  )
  h.store.show({ accountId: ACCOUNT, roomId: ROOM })
  await vi.waitFor(() =>
    expect(h.store.state.value.error).toBe('room not found'),
  )
  expect(h.store.state.value.unsupported).toBe(false)
})
