import { signal } from '@preact/signals'
import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, expect, it, vi } from 'vitest'
import { createApiClient } from '../api/client'
import {
  ACCOUNT_DATA_CHANGED,
  ROOM_DETAILS_CHANGED,
  type LiveFrame,
} from '../api/frames'
import {
  createImagePacksStore,
  packKey,
  type ImagePack,
  type ImagePackList,
} from './image-packs'
import type { LiveConnection } from './live-connection'

const BASE_URL = 'http://axon.test'
const LIST = `${BASE_URL}/v1/accounts/:account/image-packs`
const ENABLED = `${LIST}/enabled`
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'
const OTHER = '6b53f7f0-0000-4000-8000-000000000002'
const ROOM = '!room:hs'

const server = setupServer()
const disposers: Array<() => void> = []
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  for (const dispose of disposers.splice(0)) dispose()
  server.resetHandlers()
})
afterAll(() => server.close())

function pack(stateKey: string, enabled: boolean): ImagePack {
  return {
    room_id: ROOM,
    state_key: stateKey,
    event_id: '$pack',
    event_type: 'm.room.image_pack',
    display_name: null,
    avatar_url: null,
    attribution: null,
    usage: ['emoticon'],
    image_count: 1,
    images: null,
    unusable_shortcodes: [],
    own: false,
    enabled,
    can_edit: false,
    partial: false,
  }
}

/**
 * A server with two packs in one room, at the empty state key and at `b`, and
 * one enabled pack that is gone. Answers can be held, and each is computed
 * when its request arrives, so a test decides what a read saw and the order
 * in which answers land.
 */
function harness() {
  const enabled = new Set(['gone'])
  const reads: string[] = []
  const bodies: unknown[] = []
  const held: Array<() => void> = []
  const control = {
    holding: false,
    failWrite: null as { status: number; landed: boolean } | null,
    failRead: false,
  }
  const later = (body: Response): Response | Promise<Response> =>
    control.holding
      ? new Promise<Response>((resolve) => held.push(() => resolve(body)))
      : body
  const error = (status: number) =>
    HttpResponse.json(
      { error: { code: 'upstream', message: 'no luck' } },
      { status },
    )
  const list = (): ImagePackList => ({
    packs: [pack('', enabled.has('')), pack('b', enabled.has('b'))],
    unavailable: enabled.has('gone')
      ? [{ room_id: ROOM, state_key: 'gone', joined: true }]
      : [],
    partial: false,
  })
  server.use(
    http.get(LIST, ({ params }) => {
      reads.push(String(params.account))
      return later(
        control.failRead ? error(500) : HttpResponse.json({ data: list() }),
      )
    }),
    http.put(ENABLED, async ({ request }) => {
      const body = (await request.json()) as {
        state_key: string
        enabled: boolean
      }
      bodies.push(body)
      if (control.failWrite === null || control.failWrite.landed) {
        if (body.enabled) enabled.add(body.state_key)
        else enabled.delete(body.state_key)
      }
      return later(
        control.failWrite === null
          ? HttpResponse.json({ data: {} })
          : error(control.failWrite.status),
      )
    }),
  )
  const listeners = new Set<(frame: LiveFrame) => void>()
  const reconnects = signal(0)
  const live = {
    reconnects,
    subscribe: (listener: (frame: LiveFrame) => void) => {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
  } as unknown as LiveConnection
  const api = createApiClient(
    { getToken: () => 'tok', onAuthFailure: () => {} } as never,
    BASE_URL,
  )
  const store = createImagePacksStore(api, live)
  disposers.push(store.dispose)
  return {
    store,
    enabled,
    reads,
    bodies,
    held,
    control,
    reconnects,
    emit: (type: string, payload: unknown, accountId = ACCOUNT) => {
      for (const listener of listeners) listener({ type, accountId, payload })
    },
    /** The switches the store shows, by state key. */
    switches: () =>
      Object.fromEntries(
        store.state.value
          .get(ACCOUNT)
          ?.value?.packs.map((each) => [each.state_key, each.enabled]) ?? [],
      ),
  }
}

const ref = (stateKey: string) => ({ roomId: ROOM, stateKey })
const packsChanged = { room_id: ROOM, sources: ['image_packs'] }

async function shown(h: ReturnType<typeof harness>) {
  h.store.show([ACCOUNT])
  await vi.waitFor(() =>
    expect(h.store.state.value.get(ACCOUNT)?.value).not.toBeNull(),
  )
}

it('reads each account once when shown, and again when shown anew', async () => {
  const h = harness()
  h.store.show([ACCOUNT])
  h.store.show([ACCOUNT, OTHER])
  await vi.waitFor(() =>
    expect(h.store.state.value.get(OTHER)?.value).not.toBeNull(),
  )
  expect(h.reads).toEqual([ACCOUNT, OTHER])

  h.store.show([OTHER])
  expect(h.store.state.value.has(ACCOUNT)).toBe(false)
  h.store.show([ACCOUNT, OTHER])
  await vi.waitFor(() => expect(h.reads).toEqual([ACCOUNT, OTHER, ACCOUNT]))
})

it.each([
  ['a pack', ROOM_DETAILS_CHANGED, packsChanged],
  [
    'a joined room or space link',
    ROOM_DETAILS_CHANGED,
    { room_id: ROOM, sources: ['space_graph'] },
  ],
  ...[
    'm.image_pack.rooms',
    'im.ponies.emote_rooms',
    'im.ponies.user_emotes',
  ].map((event_type): [string, string, unknown] => [
    event_type,
    ACCOUNT_DATA_CHANGED,
    { event_type, content: {} },
  ]),
])('drops and re-reads packs on a change to %s', async (_n, type, payload) => {
  const h = harness()
  await shown(h)
  const before = h.store.revision(ACCOUNT)
  h.emit(type, payload)
  expect(h.store.revision(ACCOUNT)).toBe(before + 1)
  expect(h.store.revision(OTHER)).toBe(0)
  await vi.waitFor(() => expect(h.reads).toHaveLength(2))
})

it('ignores frames that change no pack, and only counts for hidden accounts', async () => {
  const h = harness()
  await shown(h)
  h.emit(ROOM_DETAILS_CHANGED, { room_id: ROOM, sources: ['members'] })
  h.emit(ACCOUNT_DATA_CHANGED, { event_type: 'm.direct', content: {} })
  expect(h.store.revision(ACCOUNT)).toBe(0)
  h.emit(ROOM_DETAILS_CHANGED, packsChanged, OTHER)
  expect(h.store.revision(OTHER)).toBe(1)
  h.store.refresh(OTHER)
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.reads).toEqual([ACCOUNT])
})

it('drops every account and re-reads the shown ones on a reconnect', async () => {
  const h = harness()
  await shown(h)
  h.reconnects.value = 1
  expect(h.store.revision(ACCOUNT)).toBe(1)
  expect(h.store.revision(OTHER)).toBe(1)
  await vi.waitFor(() => expect(h.reads).toEqual([ACCOUNT, ACCOUNT]))
})

it('answers a burst of changes during a read with one more read', async () => {
  const h = harness()
  await shown(h)
  h.control.holding = true
  for (let n = 0; n < 5; n += 1) h.emit(ROOM_DETAILS_CHANGED, packsChanged)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  h.control.holding = false
  h.held[0]()
  await vi.waitFor(() => expect(h.reads).toHaveLength(3))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.reads).toHaveLength(3)
})

it('switches one pack, at the empty state key too, and counts the change', async () => {
  const h = harness()
  await shown(h)
  const write = h.store.setEnabled(ACCOUNT, [ref('')], true)
  expect(h.store.state.value.get(ACCOUNT)?.saving).toEqual(
    new Map([[packKey(ROOM, ''), true]]),
  )
  // The same pack is still saving, so this one is not sent.
  await h.store.setEnabled(ACCOUNT, [ref('')], false)
  await write
  expect(h.bodies).toEqual([{ room_id: ROOM, state_key: '', enabled: true }])
  expect(h.switches()).toEqual({ '': true, b: false })
  expect(h.store.state.value.get(ACCOUNT)?.saving.size).toBe(0)
  expect(h.store.revision(ACCOUNT)).toBe(1)
})

it('drops an unavailable pack from the list once it is switched off', async () => {
  const h = harness()
  await shown(h)
  expect(h.store.state.value.get(ACCOUNT)?.value?.unavailable).toHaveLength(1)
  await h.store.setEnabled(ACCOUNT, [ref('gone')], false)
  expect(h.store.state.value.get(ACCOUNT)?.value?.unavailable).toEqual([])
})

it('does not apply a read that a write overtook', async () => {
  const h = harness()
  await shown(h)
  const seen: unknown[] = []
  disposers.push(h.store.state.subscribe(() => seen.push(h.switches()['b'])))
  // This read sees the pack off and is answered after the write has landed.
  h.control.holding = true
  h.store.refresh(ACCOUNT)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  h.control.holding = false
  await h.store.setEnabled(ACCOUNT, [ref('b')], true)
  seen.length = 0
  h.held[0]()
  await vi.waitFor(() => expect(h.reads).toHaveLength(3))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(seen).not.toContain(false)
  expect(h.switches()).toEqual({ '': false, b: true })
})

it('keeps the old switch and says why when a write is refused', async () => {
  const h = harness()
  await shown(h)
  h.control.failWrite = { status: 400, landed: false }
  await h.store.setEnabled(ACCOUNT, [ref('b')], true)
  await vi.waitFor(() => expect(h.reads).toHaveLength(2))
  expect(h.switches()).toEqual({ '': false, b: false })
  const failures = () => h.store.state.value.get(ACCOUNT)?.failures
  expect(failures()?.get(packKey(ROOM, 'b'))?.message).toBe(
    'Could not change this pack: no luck',
  )
  expect(h.store.revision(ACCOUNT)).toBe(0)

  h.control.failWrite = null
  await h.store.setEnabled(ACCOUNT, [ref('b')], true)
  expect(failures()?.size).toBe(0)
})

it('clears the failure when a read finds that the write landed after all', async () => {
  const h = harness()
  await shown(h)
  h.control.failWrite = { status: 504, landed: true }
  h.control.holding = true
  const write = h.store.setEnabled(ACCOUNT, [ref('b')], true)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  h.held[0]()
  await write
  expect(
    h.store.state.value.get(ACCOUNT)?.failures.get(packKey(ROOM, 'b'))?.message,
  ).toBe('The homeserver has not confirmed this yet: no luck')
  await vi.waitFor(() => expect(h.held).toHaveLength(2))
  h.held[1]()
  await vi.waitFor(() => expect(h.switches()['b']).toBe(true))
  expect(h.store.state.value.get(ACCOUNT)?.failures.size).toBe(0)
})

it('keeps the packs through a failed re-read, and recovers', async () => {
  const h = harness()
  await shown(h)
  h.control.failRead = true
  h.store.refresh(ACCOUNT)
  await vi.waitFor(() =>
    expect(h.store.state.value.get(ACCOUNT)?.error).toBe('no luck'),
  )
  expect(h.switches()).toEqual({ '': false, b: false })
  h.control.failRead = false
  h.store.refresh(ACCOUNT)
  await vi.waitFor(() =>
    expect(h.store.state.value.get(ACCOUNT)?.error).toBeNull(),
  )
})

it('writes several packs one at a time, and reads once after the last', async () => {
  const h = harness()
  await shown(h)
  h.control.holding = true
  const all = h.store.setEnabled(ACCOUNT, [ref(''), ref('b')], true)
  const saving = () => [
    ...(h.store.state.value.get(ACCOUNT)?.saving.keys() ?? []),
  ]
  expect(saving()).toHaveLength(2)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.bodies).toHaveLength(1)
  h.held[0]()
  // The first has landed, and its announcement does not read in between.
  await vi.waitFor(() => expect(saving()).toEqual([packKey(ROOM, 'b')]))
  expect(h.switches()).toEqual({ '': true, b: false })
  h.emit(ACCOUNT_DATA_CHANGED, {
    event_type: 'm.image_pack.rooms',
    content: {},
  })
  await vi.waitFor(() => expect(h.held).toHaveLength(2))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.reads).toHaveLength(1)
  h.control.holding = false
  h.held[1]()
  expect(await all).toBe(true)
  await vi.waitFor(() => expect(h.reads).toHaveLength(2))
  expect(h.switches()).toEqual({ '': true, b: true })
})

it('stops at the first of several that fails', async () => {
  const h = harness()
  await shown(h)
  h.control.failWrite = { status: 400, landed: false }
  expect(await h.store.setEnabled(ACCOUNT, [ref(''), ref('b')], true)).toBe(
    false,
  )
  expect(h.bodies).toHaveLength(1)
  const state = h.store.state.value.get(ACCOUNT)
  expect(state?.saving.size).toBe(0)
  expect([...(state?.failures.keys() ?? [])]).toEqual([packKey(ROOM, '')])
})

it('leaves a newer change alone when a later pack of several fails', async () => {
  const h = harness()
  await shown(h)
  h.control.holding = true
  const all = h.store.setEnabled(ACCOUNT, [ref(''), ref('b')], true)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  h.control.failWrite = { status: 400, landed: false }
  h.held[0]()
  await vi.waitFor(() => expect(h.held).toHaveLength(2))
  h.control.failWrite = null
  // The first is saved, so it can be changed again while the second saves.
  const undo = h.store.setEnabled(ACCOUNT, [ref('')], false)
  h.held[1]()
  expect(await all).toBe(false)
  expect([...(h.store.state.value.get(ACCOUNT)?.saving ?? [])]).toEqual([
    [packKey(ROOM, ''), false],
  ])
  await vi.waitFor(() => expect(h.held).toHaveLength(3))
  h.control.holding = false
  h.held[2]()
  expect(await undo).toBe(true)
  expect(h.store.state.value.get(ACCOUNT)?.saving.size).toBe(0)
})

it('goes on writing when the account is hidden, and shows it again as saving', async () => {
  const h = harness()
  await shown(h)
  h.control.holding = true
  const all = h.store.setEnabled(ACCOUNT, [ref(''), ref('b')], true)
  await vi.waitFor(() => expect(h.held).toHaveLength(1))
  h.store.show([])
  h.held[0]()
  await vi.waitFor(() => expect(h.held).toHaveLength(2))
  h.control.holding = false
  // The list loads at once, without waiting for the writes to end.
  await shown(h)
  expect([...h.store.state.value.get(ACCOUNT)!.saving.keys()]).toEqual([
    packKey(ROOM, 'b'),
  ])
  h.held[1]()
  await all
  expect(h.store.state.value.get(ACCOUNT)?.saving.size).toBe(0)
  expect(h.switches()).toEqual({ '': true, b: true })
})

it('sends separate changes to one account in turn, past one that fails', async () => {
  const h = harness()
  await shown(h)
  h.control.holding = true
  h.control.failWrite = { status: 400, landed: false }
  const first = h.store.setEnabled(ACCOUNT, [ref('')], true)
  const second = h.store.setEnabled(ACCOUNT, [ref('b')], true)
  const elsewhere = h.store.setEnabled(OTHER, [ref('')], true)
  // Another account does not wait for this one.
  await vi.waitFor(() => expect(h.held).toHaveLength(2))
  await new Promise((resolve) => setTimeout(resolve, 20))
  expect(h.held).toHaveLength(2)
  expect(h.store.state.value.get(ACCOUNT)?.saving.size).toBe(2)
  h.control.failWrite = null
  h.held[0]()
  expect(await first).toBe(false)
  await vi.waitFor(() =>
    expect(h.bodies.at(-1)).toEqual({
      room_id: ROOM,
      state_key: 'b',
      enabled: true,
    }),
  )
  h.control.holding = false
  await vi.waitFor(() => {
    for (const answer of h.held) answer()
    expect(h.store.state.value.get(ACCOUNT)?.saving.size).toBe(0)
  })
  expect(await second).toBe(true)
  await elsewhere
})
