import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { effect } from '@preact/signals'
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
import { memoryStorage } from '../test/memory-storage'
import { isLikelyDm, roomKey, roomTitle, type RoomDto } from './room-list'
import type { EventDto } from './timeline'
import { createMemberDirectory } from './member-directory'
import {
  createRoomsStore,
  FORGET_PENDING_MESSAGE,
  LEAVE_PENDING_MESSAGE,
  PENDING_MEMBERSHIP_REFRESH_DELAYS_MS,
  roomMetadataPatch,
  type RoomsStoreOptions,
} from './rooms'

const BASE_URL = 'http://axon.test'
const ACCOUNT = '6b53f7f0-0000-4000-8000-000000000001'

const NAMED = {
  account_id: ACCOUNT,
  account_user_id: '@me:example.org',
  room_id: '!ops:hs',
  name: 'Ops',
  last_activity_ts: 100,
  notification_count: 0,
  highlight_count: 0,
}
const UNNAMED = {
  account_id: ACCOUNT,
  account_user_id: '@me:example.org',
  room_id: '!dm:hs',
  last_activity_ts: 200,
  notification_count: 0,
  highlight_count: 0,
  is_direct: true,
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

/**
 * Every store a test made, signed out after it: a preview batch that failed
 * against a test without a handler for it is retried seconds later, and must
 * not land in whichever test is running by then.
 */
const madeStores: ReturnType<typeof createRoomsStore>[] = []
afterEach(() => {
  for (const store of madeStores.splice(0)) {
    store.resetSession()
  }
})

function makeStore(storage = memoryStorage(), options: RoomsStoreOptions = {}) {
  const api = createApiClient(
    {
      getToken: () => 'tok-test',
      onAuthFailure: () => {},
      LoginBootstrap: () => null,
    },
    BASE_URL,
  )
  const store = createRoomsStore(api, storage, null, options)
  madeStores.push(store)
  return store
}

interface RoomRef {
  account_id: string
  room_id: string
}

/** A `RoomPreviewDto` for `room`, `fields` overriding the defaults. */
function previewDto(room: RoomRef, fields: Record<string, unknown> = {}) {
  return {
    account_id: room.account_id,
    room_id: room.room_id,
    event_id: '$latest',
    sender: '@bob:example.org',
    sender_display_name: null,
    origin_ts: 1,
    msgtype: 'm.text',
    body: 'hello',
    truncated: false,
    ...fields,
  }
}

/** A live text message in `roomId`, as a `timeline.event` frame carries it. */
function liveMessage(
  eventId: string,
  sender: string,
  ts = 500,
  roomId: string = NAMED.room_id,
): EventDto {
  return {
    account_id: ACCOUNT,
    room_id: roomId,
    event_id: eventId,
    origin_ts: ts,
    // Required by the generated contract; irrelevant to this store's
    // behavior, which keys on origin_ts (ADR 0089).
    arrival_order: 1,
    sender,
    type: 'm.room.message',
    state_key: null,
    body: '**Hello** from [live](https://example.org)',
    content: { msgtype: 'm.text', body: 'Hello from live' } as never,
    redacted: false,
    edited: false,
    edit_count: 0,
  }
}

/** A live `m.room.member` state event for `stateKey` in the DM. */
function liveMember(
  eventId: string,
  stateKey: string,
  avatarUrl: string | null,
): EventDto {
  return {
    ...liveMessage(eventId, stateKey, 600, UNNAMED.room_id),
    type: 'm.room.member',
    state_key: stateKey,
    body: null,
    content: {
      membership: 'join',
      ...(avatarUrl === null ? {} : { avatar_url: avatarUrl }),
    } as never,
  }
}

/** Mirrors `ROOM_TITLE_CACHE_KEY`, which the store keeps private. */
const TITLE_CACHE_KEY = 'axon.room_titles.v1'

/**
 * The unnamed DM as a server that has filled `display_name` (ADR 0118) returns
 * it. `Bob` is the SDK's calculated name for it.
 */
const UNNAMED_NAMED_BY_SERVER = { ...UNNAMED, display_name: 'Bob' }

/** The `/members` roster of the DM: Bob, whose avatar the row borrows. */
const DM_MEMBERS = [
  { user_id: '@me:example.org', membership: 'join', display_name: 'Me' },
  {
    user_id: '@bob:example.org',
    membership: 'join',
    // Deliberately not `Bob`: a title read from here would show `Robert`.
    display_name: 'Robert',
    avatar_url: 'mxc://hs/bob',
  },
]

/** The held row for `ref`, as a rendered row would hand it to the store. */
function held(
  store: ReturnType<typeof createRoomsStore>,
  ref: RoomRef,
): RoomDto {
  const found = store.rooms.value.find((room) => roomKey(room) === roomKey(ref))
  if (found === undefined) {
    throw new Error(`no row for ${roomKey(ref)}`)
  }
  return found
}

/** One named room plus a DM the server titles `Bob`. */
function useTitleHandlers(): void {
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({ data: [NAMED, UNNAMED_NAMED_BY_SERVER] }),
    ),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: DM_MEMBERS }),
    ),
  )
}

describe('createRoomsStore', () => {
  it('follows a pre-resume list read with a fresh read at the new cursor', async () => {
    const cursors: (string | null)[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, ({ request }) => {
        cursors.push(new URL(request.url).searchParams.get('since'))
        return HttpResponse.json({
          data: [{ ...NAMED, name: cursors.length === 1 ? 'Old' : 'New' }],
          cursor: 'v' + cursors.length,
          full: true,
        })
      }),
    )
    const store = makeStore()
    const first = store.refresh()
    const second = store.refresh({
      reason: 'resume',
      signal: new AbortController().signal,
    })
    await Promise.all([first, second])
    expect(cursors).toEqual([null, 'v1'])
    expect(store.rooms.value[0].name).toBe('New')
  })

  it('titles unnamed rooms from display_name, direct or not, without a members title fetch', async () => {
    // The ADR 0118 bug: an unnamed room missing from `m.direct` rendered as its
    // room id, because the title fetch was gated on `is_direct`.
    const group = {
      ...UNNAMED,
      room_id: '!group:hs',
      is_direct: false,
      display_name: 'Alice, Carol',
    }
    const memberCalls: string[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED_NAMED_BY_SERVER, group] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        ({ params }) => {
          memberCalls.push(String(params.roomId))
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )

    const store = makeStore()
    await store.refresh()

    expect(store.loading.value).toBe(false)
    expect(store.rooms.value).toHaveLength(3)
    const title = (key: string) =>
      roomTitle(
        store.rooms.value.find((room) => roomKey(room) === key)!,
        store.titles.value,
      )
    expect(title(roomKey(UNNAMED))).toBe('Bob')
    expect(title(roomKey(group))).toBe('Alice, Carol')
    // The titles are cached as soon as the list lands, not after a fetch.
    expect(store.titles.value.get(roomKey(UNNAMED))).toBe('Bob')
    expect(store.titles.value.get(roomKey(group))).toBe('Alice, Carol')

    // The refresh itself reads no member list at all (issue #992).
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(memberCalls).toEqual([])

    // A rendered row asks for its own: the one `/members` request is the
    // DM's, for its avatar; the title above still reads `Bob`, not the
    // roster's `Robert`.
    for (const room of store.rooms.value) {
      store.hydrateDmAvatar(room)
    }
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob'),
    )
    expect(memberCalls).toEqual(['!dm:hs'])
    expect(title(roomKey(UNNAMED))).toBe('Bob')

    // Neither a second refresh nor the row rendering again re-fetches it.
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(memberCalls).toHaveLength(1)
  })

  it('keeps the room-id fallback for an unnamed room the server has not titled yet', async () => {
    let memberCalls = 0
    const plain = { ...UNNAMED, room_id: '!plain:hs', is_direct: false }
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [plain] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )

    const store = makeStore()
    await store.refresh()
    await new Promise((resolve) => setTimeout(resolve, 10))

    expect(roomTitle(store.rooms.value[0], store.titles.value)).toBe(
      '!plain:hs',
    )
    expect(store.titles.value.has(roomKey(plain))).toBe(false)
    expect(memberCalls).toBe(0)
  })

  it('caches the other user’s avatar for a 1:1 DM with no room avatar', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        () =>
          HttpResponse.json({
            data: [
              {
                user_id: '@me:example.org',
                membership: 'join',
              },
              {
                user_id: '@bob:example.org',
                membership: 'join',
                display_name: 'Bob',
                avatar_url: 'mxc://hs/bob',
              },
            ],
          }),
      ),
    )

    const store = makeStore()
    await store.refresh()
    // Read in a render, the way a row subscribes to it.
    const seen: (string | null)[] = []
    const dispose = effect(() => {
      seen.push(store.dmAvatar(roomKey(UNNAMED)))
    })
    store.hydrateDmAvatar(held(store, NAMED))
    store.hydrateDmAvatar(held(store, UNNAMED))
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob'),
    )
    expect(store.dmAvatar(roomKey(NAMED))).toBeNull()
    expect(seen).toEqual([null, 'mxc://hs/bob'])

    store.resetSession()
    expect(store.dmAvatar(roomKey(UNNAMED))).toBeNull()
    expect(seen).toEqual([null, 'mxc://hs/bob', null])
    dispose()
  })

  it('wakes only the row whose avatar landed (issue #250)', async () => {
    const other = { ...UNNAMED, room_id: '!dm2:hs' }
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED, other] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        () => HttpResponse.json({ data: DM_MEMBERS }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm2:hs')}/members`,
        // A peer without an avatar: the answer is "none", the value the row
        // already shows, so it must not wake the row.
        () =>
          HttpResponse.json({
            data: [
              DM_MEMBERS[0],
              { user_id: '@carol:example.org', membership: 'join' },
            ],
          }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    // Both rows rendered, each reading its own avatar.
    const bobRow: (string | null)[] = []
    const disposeBob = effect(() => {
      bobRow.push(store.dmAvatar(roomKey(UNNAMED)))
    })
    let otherRenders = 0
    const disposeOther = effect(() => {
      store.dmAvatar(roomKey(other))
      otherRenders += 1
    })
    store.hydrateDmAvatar(held(store, UNNAMED))
    store.hydrateDmAvatar(held(store, other))
    await vi.waitFor(() => expect(bobRow).toEqual([null, 'mxc://hs/bob']))
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(otherRenders).toBe(1)
    disposeBob()
    disposeOther()
  })

  it('persists room titles and starts the next store from the cache', async () => {
    useTitleHandlers()
    const storage = memoryStorage()
    const first = makeStore(storage)
    await first.refresh()
    expect(first.titles.value.get(roomKey(UNNAMED))).toBe('Bob')

    const second = makeStore(storage)
    expect(second.titles.value.get(roomKey(NAMED))).toBe('Ops')
    expect(second.titles.value.get(roomKey(UNNAMED))).toBe('Bob')
  })

  it('drops the persisted title cache when the session ends', async () => {
    useTitleHandlers()
    const storage = memoryStorage()
    const store = makeStore(storage)
    await store.refresh()
    expect(store.titles.value.get(roomKey(UNNAMED))).toBe('Bob')
    expect(storage.getItem(TITLE_CACHE_KEY)).not.toBeNull()

    store.resetSession()

    // For a DM this is the correspondent's display name. Leaving it readable in
    // localStorage lets the next user of a shared browser see who the previous
    // one was talking to, with no session left to expire it (#115).
    expect(storage.getItem(TITLE_CACHE_KEY)).toBeNull()
    expect(store.titles.value.size).toBe(0)

    // The cache is only an optimization: a new session titles the room from
    // the list again without it (WCR-02).
    const next = makeStore(storage)
    expect(next.titles.value.size).toBe(0)
    await next.refresh()
    expect(next.titles.value.get(roomKey(UNNAMED))).toBe('Bob')
  })

  it('does not apply a DM avatar from a members fetch that lands after sign-out', async () => {
    let release: (() => void) | undefined
    const inFlight = new Promise<void>((resolve) => {
      release = resolve
    })
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        async () => {
          await inFlight
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))

    // Sign out with the `/members` read still in flight.
    store.resetSession()

    release?.()
    await new Promise((resolve) => setTimeout(resolve, 20))

    // An unguarded completion would show the previous reader's correspondent
    // in the next reader's list (#115).
    expect(store.dmAvatar(roomKey(UNNAMED))).toBeNull()
  })

  it('teaches the name directory nothing from a members fetch that lands after sign-out', async () => {
    let release: (() => void) | undefined
    const inFlight = new Promise<void>((resolve) => {
      release = resolve
    })
    let asked = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        async () => {
          asked += 1
          await inFlight
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const directory = createMemberDirectory()
    const store = makeStore(memoryStorage(), { memberDirectory: directory })
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))
    // Both `/members` readers out at once: the DM avatar's, and the roster
    // read behind "is there a DM with Bob already?".
    const lookup = store.createDm(ACCOUNT, '@bob:example.org')
    await vi.waitFor(() => expect(asked).toBe(2))

    // Sign out with both in flight. `resetSession` alone, without the
    // directory's own wipe, so the store's guard is what is under test.
    store.resetSession()
    release?.()
    await lookup
    await new Promise((resolve) => setTimeout(resolve, 20))

    expect(directory.lookup(ACCOUNT, '@bob:example.org')).toBeUndefined()
  })

  it('teaches the name directory from the lists it reads', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        () => HttpResponse.json({ data: DM_MEMBERS }),
      ),
    )
    const directory = createMemberDirectory()
    const store = makeStore(memoryStorage(), { memberDirectory: directory })
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))

    await vi.waitFor(() =>
      expect(directory.lookup(ACCOUNT, '@bob:example.org')?.display_name).toBe(
        'Robert',
      ),
    )
  })

  it('drops the persisted title cache even before the first refresh lands', () => {
    // The pristine-store early return in `resetSession` skips the rest of the
    // wipe, but `titles` was already loaded from storage at construction — so
    // signing out mid-first-refresh must still clear it.
    const storage = memoryStorage({
      [TITLE_CACHE_KEY]: JSON.stringify({
        version: 1,
        titles: [[roomKey(UNNAMED), 'Bob']],
      }),
    })
    const store = makeStore(storage)
    expect(store.titles.value.get(roomKey(UNNAMED))).toBe('Bob')

    store.resetSession()

    expect(storage.getItem(TITLE_CACHE_KEY)).toBeNull()
    expect(store.titles.value.size).toBe(0)
  })

  it('keeps the title and the error banner when the avatar fetch fails', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED_NAMED_BY_SERVER] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        () =>
          HttpResponse.json(
            { error: { code: 'not_found', message: 'no such room' } },
            { status: 404 },
          ),
      ),
    )

    const store = makeStore()
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))
    await new Promise((resolve) => setTimeout(resolve, 10))

    expect(roomTitle(store.rooms.value[0], store.titles.value)).toBe('Bob')
    expect(store.dmAvatar(roomKey(UNNAMED))).toBeNull()
    expect(store.error.value).toBeNull()
  })

  it('applies a live display name to the row and the title cache (ADR 0118)', async () => {
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED, UNNAMED] })
      }),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
        () => HttpResponse.json({ data: [] }),
      ),
    )
    const storage = memoryStorage()
    const store = makeStore(storage)
    await store.refresh()
    const dm = () =>
      store.rooms.value.find((room) => roomKey(room) === roomKey(UNNAMED))!
    expect(roomTitle(dm(), store.titles.value)).toBe('!dm:hs')

    store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bob')
    expect(dm().display_name).toBe('Bob')
    expect(roomTitle(dm(), store.titles.value)).toBe('Bob')
    expect(makeStore(storage).titles.value.get(roomKey(UNNAMED))).toBe('Bob')

    // A member renaming themselves reaches the title the same way.
    store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bobby')
    expect(roomTitle(dm(), store.titles.value)).toBe('Bobby')

    // A repeat is not a write.
    const before = store.rooms.value
    store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bobby')
    expect(store.rooms.value).toBe(before)

    // A named room keeps its name: state comes first.
    store.noteDisplayName(ACCOUNT, NAMED.room_id, 'Alice, Bob')
    expect(
      roomTitle(
        store.rooms.value.find((room) => roomKey(room) === roomKey(NAMED))!,
        store.titles.value,
      ),
    ).toBe('Ops')

    // The first fill sends one frame per room (ADR 0118); a room this list
    // does not hold must not cost a `/v1/rooms` re-read apiece.
    store.noteDisplayName(ACCOUNT, '!elsewhere:hs', 'Carol')
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(listCalls).toBe(1)
  })

  it('noteActivity advances last_activity_ts and ignores older stamps (WCR-08)', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    // NAMED (ts 100) is not the freshest; a newer stamp re-publishes the list.
    const before = store.rooms.value
    store.noteActivity(ACCOUNT, NAMED.room_id, 500)
    expect(store.rooms.value).not.toBe(before)
    expect(
      store.rooms.value.find((r) => r.room_id === NAMED.room_id)!
        .last_activity_ts,
    ).toBe(500)

    // An older or equal stamp is inert.
    const after = store.rooms.value
    store.noteActivity(ACCOUNT, NAMED.room_id, 400)
    store.noteActivity(ACCOUNT, NAMED.room_id, 500)
    expect(store.rooms.value).toBe(after)
  })

  it('a burst in the already-freshest room does not re-publish the list (WCR-08)', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    // Make NAMED the freshest, then burst it: the first bump re-sorts, the
    // rest must not trigger an O(rooms) copy + full list re-render each.
    store.noteActivity(ACCOUNT, NAMED.room_id, 500)
    const published = store.rooms.value
    store.noteActivity(ACCOUNT, NAMED.room_id, 600)
    store.noteActivity(ACCOUNT, NAMED.room_id, 700)
    expect(store.rooms.value).toBe(published)
    // The stamp still advanced (in place) so ordering stays correct.
    expect(
      store.rooms.value.find((r) => r.room_id === NAMED.room_id)!
        .last_activity_ts,
    ).toBe(700)
  })

  it('updates a room preview from a live message without a timeline refetch', async () => {
    let timelineCalls = 0
    let memberCalls = 0
    const asked: unknown[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({ data: [] })
        },
      ),
      http.post(`${BASE_URL}/v1/rooms/previews`, async ({ request }) => {
        asked.push(await request.json())
        return HttpResponse.json({
          data: [
            previewDto(NAMED, {
              event_id: '$live',
              sender: '@adam:example.org',
              sender_display_name: 'Adam',
              body: 'Hello from live',
            }),
          ],
        })
      }),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/timeline`,
        () => {
          timelineCalls += 1
          return HttpResponse.json({ data: { events: [], next_cursor: null } })
        },
      ),
    )
    const store = makeStore(undefined, { previewBatchDelayMs: 0 })
    await store.refresh()

    store.noteTimelineEvent(liveMessage('$live', '@adam:example.org'))

    expect(store.preview(roomKey(NAMED))?.body).toBe('Hello from live')
    // Until the batch read names the sender: their user id's localpart.
    expect(store.preview(roomKey(NAMED))?.senderDisplay).toBe('@adam')
    expect(
      store.senderDisplay(ACCOUNT, NAMED.room_id, '@adam:example.org'),
    ).toBe('@adam')
    await vi.waitFor(() =>
      expect(store.preview(roomKey(NAMED))?.senderDisplay).toBe('Adam'),
    )
    expect(
      store.senderDisplay(ACCOUNT, NAMED.room_id, '@adam:example.org'),
    ).toBe('Adam')
    expect(asked).toEqual([
      { rooms: [{ account_id: ACCOUNT, room_id: NAMED.room_id }] },
    ])

    // The name is known now: the next message from them asks for nothing.
    store.noteTimelineEvent(liveMessage('$live-2', '@adam:example.org', 600))
    expect(store.preview(roomKey(NAMED))).toEqual({
      eventId: '$live-2',
      senderDisplay: 'Adam',
      body: 'Hello from live',
    })
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(asked).toHaveLength(1)
    expect(timelineCalls).toBe(0)
    expect(memberCalls).toBe(0)
  })

  it.each([false, true])(
    'hides live spoiler previews (replacement event: %s)',
    async (replacement) => {
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({ data: [NAMED] }),
        ),
      )
      const store = makeStore()
      await store.refresh()
      const spoiler = {
        msgtype: 'm.text',
        body: 'secret ending',
        format: 'org.matrix.custom.html',
        formatted_body: '<span DATA-MX-SPOILER="Plot">secret ending</span>',
      }
      store.noteTimelineEvent({
        ...liveMessage('$spoiler', '@adam:example.org'),
        body: replacement ? '* secret ending' : spoiler.body,
        content: (replacement
          ? { 'm.new_content': spoiler }
          : spoiler) as never,
        relates_to: replacement
          ? ({ rel_type: 'm.replace', event_id: '$original' } as never)
          : null,
      })
      expect(store.preview(roomKey(NAMED))?.body).toBe('(spoiler)')
    },
  )

  it('uses the replacement body when a live edit removes a spoiler', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.noteTimelineEvent({
      ...liveMessage('$replacement', '@adam:example.org'),
      body: '* secret ending',
      content: {
        msgtype: 'm.text',
        body: '* secret ending',
        format: 'org.matrix.custom.html',
        formatted_body: '<span data-mx-spoiler>secret ending</span>',
        'm.new_content': { msgtype: 'm.text', body: 'Ordinary edit' },
      } as never,
      relates_to: { rel_type: 'm.replace', event_id: '$original' } as never,
    })

    expect(store.preview(roomKey(NAMED))?.body).toBe('Ordinary edit')
  })

  it.each([
    ['missing replacement', {}, {}, 'fallback text'],
    [
      'fallback spoiler',
      {
        format: 'org.matrix.custom.html',
        formatted_body: '<span data-mx-spoiler>fallback text</span>',
      },
      { 'm.new_content': { msgtype: 'm.text', body: 42 } },
      '(spoiler)',
    ],
    [
      'replacement spoiler without a body',
      {},
      {
        'm.new_content': {
          format: 'org.matrix.custom.html',
          formatted_body: '<span data-mx-spoiler>fallback text</span>',
        },
      },
      '(spoiler)',
    ],
  ])(
    'uses the live edit fallback for %s',
    async (_case, fallbackFields, replacementFields, expected) => {
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({ data: [NAMED] }),
        ),
      )
      const store = makeStore()
      await store.refresh()
      store.noteTimelineEvent({
        ...liveMessage('$incomplete-replacement', '@adam:example.org'),
        body: '* fallback text',
        content: {
          msgtype: 'm.text',
          body: '* fallback text',
          ...fallbackFields,
          ...replacementFields,
        } as never,
        relates_to: { rel_type: 'm.replace', event_id: '$original' } as never,
      })

      expect(store.preview(roomKey(NAMED))?.body).toBe(expected)
    },
  )

  it.each([
    { type: 'm.room.redaction' },
    { state_key: '' },
    { redacted: true },
  ])(
    'keeps the live preview when an ineligible event carries a spoiler: %j',
    async (patch) => {
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({ data: [NAMED] }),
        ),
      )
      const store = makeStore()
      await store.refresh()
      const sender = '@adam:example.org'
      const current = liveMessage('$current', sender)
      store.noteTimelineEvent(current)
      const preview = store.preview(roomKey(NAMED))
      expect(preview?.eventId).toBe(current.event_id)

      store.noteTimelineEvent({
        ...liveMessage('$ignored', sender, current.origin_ts + 1),
        body: 'secret ending',
        content: {
          msgtype: 'm.text',
          format: 'org.matrix.custom.html',
          formatted_body: '<span data-mx-spoiler>secret ending</span>',
        } as never,
        ...patch,
      })

      expect(store.preview(roomKey(NAMED))).toBe(preview)
      expect(store.rooms.value[0].last_event_id).toBe(current.event_id)
      expect(store.rooms.value[0].last_activity_ts).toBe(current.origin_ts)
    },
  )

  it('previews a poll that starts live, and not its end', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
      http.post(`${BASE_URL}/v1/rooms/previews`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.noteTimelineEvent({
      ...liveMessage('$poll', '@adam:example.org', 600),
      type: 'org.matrix.msc3381.poll.start',
      body: 'Which color?',
    })
    expect(store.preview(roomKey(NAMED))?.body).toBe('Which color?')
    store.noteTimelineEvent({
      ...liveMessage('$end', '@adam:example.org', 700),
      type: 'org.matrix.msc3381.poll.end',
      body: 'a lie',
    })
    expect(store.preview(roomKey(NAMED))?.body).toBe('Which color?')
  })

  it('a live event tying last_activity_ts still updates the preview', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    // Same millisecond as the refreshed last_activity_ts (a send burst, or a
    // frame racing a refresh that already recorded its ts): the newer event
    // must still become the preview.
    store.noteTimelineEvent({
      account_id: ACCOUNT,
      room_id: NAMED.room_id,
      event_id: '$tie',
      origin_ts: NAMED.last_activity_ts,
      // Required by the generated contract; irrelevant to this store's
      // behavior, which keys on origin_ts (ADR 0089).
      arrival_order: 2,
      sender: '@adam:example.org',
      type: 'm.room.message',
      state_key: null,
      body: 'Tied timestamp',
      content: { msgtype: 'm.text', body: 'Tied timestamp' } as never,
      redacted: false,
      edited: false,
      edit_count: 0,
    })

    expect(store.preview(roomKey(NAMED))?.body).toBe('Tied timestamp')
  })

  it('a live preview update wakes only that room preview subscriber', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    const namedKey = roomKey(NAMED)
    const unnamedKey = roomKey(UNNAMED)
    let namedRuns = 0
    let unnamedRuns = 0
    const stopNamed = effect(() => {
      store.preview(namedKey)
      namedRuns += 1
    })
    const stopUnnamed = effect(() => {
      store.preview(unnamedKey)
      unnamedRuns += 1
    })
    const namedBefore = namedRuns
    const unnamedBefore = unnamedRuns

    store.noteTimelineEvent({
      account_id: ACCOUNT,
      room_id: NAMED.room_id,
      event_id: '$live',
      origin_ts: 500,
      // Required by the generated contract; irrelevant to this store's
      // behavior, which keys on origin_ts (ADR 0089).
      arrival_order: 3,
      sender: '@adam:example.org',
      type: 'm.room.message',
      state_key: null,
      body: 'Only Ops changes',
      content: { msgtype: 'm.text', body: 'Only Ops changes' } as never,
      redacted: false,
      edited: false,
      edit_count: 0,
    })

    expect(namedRuns).toBe(namedBefore + 1)
    expect(unnamedRuns).toBe(unnamedBefore)
    stopNamed()
    stopUnnamed()
  })

  it('a non-content live event does not bump last_activity_ts or the preview', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    // A redaction newer than the room's recorded activity must not become
    // the activity marker or the preview (mirrors the server-side filter in
    // `list_rooms`, #119).
    store.noteTimelineEvent({
      account_id: ACCOUNT,
      room_id: NAMED.room_id,
      event_id: '$redaction',
      origin_ts: NAMED.last_activity_ts + 1000,
      // Required by the generated contract; irrelevant to this store's
      // behavior, which keys on origin_ts (ADR 0089).
      arrival_order: 4,
      sender: '@adam:example.org',
      type: 'm.room.redaction',
      state_key: null,
      body: null,
      content: {} as never,
      redacted: false,
      edited: false,
      edit_count: 0,
    })

    const room = store.rooms.value.find((r) => r.room_id === NAMED.room_id)
    expect(room?.last_activity_ts).toBe(NAMED.last_activity_ts)
    expect(store.preview(roomKey(NAMED))).toBeUndefined()

    // Same for a membership change (join/leave/profile update).
    store.noteTimelineEvent({
      account_id: ACCOUNT,
      room_id: NAMED.room_id,
      event_id: '$member',
      origin_ts: NAMED.last_activity_ts + 2000,
      // Required by the generated contract; irrelevant to this store's
      // behavior, which keys on origin_ts (ADR 0089).
      arrival_order: 5,
      sender: '@adam:example.org',
      type: 'm.room.member',
      state_key: '@adam:example.org',
      body: null,
      content: { membership: 'join' } as never,
      redacted: false,
      edited: false,
      edit_count: 0,
    })

    const roomAfter = store.rooms.value.find((r) => r.room_id === NAMED.room_id)
    expect(roomAfter?.last_activity_ts).toBe(NAMED.last_activity_ts)
  })

  it('a non-content event for an unknown room still triggers discovery', async () => {
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED] })
      }),
    )
    const store = makeStore()
    await store.refresh()
    expect(listCalls).toBe(1)

    // A bare join into a freshly joined, message-less room is our first
    // signal it exists — it must still trigger a re-read of the list even
    // though it doesn't count as "activity" once the room is known.
    store.noteTimelineEvent({
      account_id: ACCOUNT,
      room_id: '!new:hs',
      event_id: '$join',
      origin_ts: 900,
      // Required by the generated contract; irrelevant to this store's
      // behavior, which keys on origin_ts (ADR 0089).
      arrival_order: 6,
      sender: '@me:example.org',
      type: 'm.room.member',
      state_key: '@me:example.org',
      body: null,
      content: { membership: 'join' } as never,
      redacted: false,
      edited: false,
      edit_count: 0,
    })

    await vi.waitFor(() => expect(listCalls).toBe(2))
  })

  it('an unknown room triggers one coalesced refresh (WCR-08)', async () => {
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED] })
      }),
    )
    const store = makeStore()
    await store.refresh()
    expect(listCalls).toBe(1)

    // A frame burst for a freshly joined room re-reads the list once.
    store.noteActivity(ACCOUNT, '!new:hs', 900)
    store.noteActivity(ACCOUNT, '!new:hs', 901)
    store.noteActivity(ACCOUNT, '!new:hs', 902)
    await vi.waitFor(() => expect(listCalls).toBe(2))
    expect(listCalls).toBe(2)
  })

  it('a change refresh never settles for a read already in flight (ADR 0145 § 5)', async () => {
    let listCalls = 0
    const releases: (() => void)[] = []
    let mode: 'default' | 'mute' = 'default'
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, async () => {
        listCalls += 1
        // Each read sees the rows as they stood when it started.
        const rows = [{ ...NAMED, notification_mode: mode }]
        await new Promise<void>((resolve) => releases.push(resolve))
        return HttpResponse.json({ data: rows })
      }),
    )
    const store = makeStore()
    const first = store.refresh()
    await vi.waitFor(() => expect(listCalls).toBe(1))

    // The mode changes while the first read is out, and a burst of frames
    // says so: one read follows, after the first.
    mode = 'mute'
    const changed = [
      store.refreshAfterChange(),
      store.refreshAfterChange(),
      store.refreshAfterChange(),
    ]
    releases.shift()!()
    await first
    expect(store.rooms.value[0].notification_mode).toBe('default')

    await vi.waitFor(() => expect(listCalls).toBe(2))
    releases.shift()!()
    await Promise.all(changed)
    expect(listCalls).toBe(2)
    expect(store.rooms.value[0].notification_mode).toBe('mute')
  })

  it('setDirect marks the row, and a list read already in flight keeps it', async () => {
    const releases: (() => void)[] = []
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, async () => {
        listCalls += 1
        // Read before the write: the room is not yet direct.
        const rows = [{ ...NAMED, is_direct: false }]
        if (listCalls > 1) {
          await new Promise<void>((resolve) => releases.push(resolve))
        }
        return HttpResponse.json({ data: rows })
      }),
      http.put(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/direct`,
        () => HttpResponse.json({ data: {} }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    const inFlight = store.refresh()
    await vi.waitFor(() => expect(listCalls).toBe(2))

    expect(await store.setDirect(ACCOUNT, NAMED.room_id, true)).toEqual({
      ok: true,
    })
    expect(isLikelyDm(store.rooms.value[0])).toBe(true)

    releases.shift()!()
    await inFlight
    expect(isLikelyDm(store.rooms.value[0])).toBe(true)
  })

  it('setDirect leaves the row alone when the write fails', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.delete(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(UNNAMED.room_id)}/direct`,
        () =>
          HttpResponse.json(
            { error: { code: 'upstream', message: 'homeserver said no' } },
            { status: 502 },
          ),
      ),
    )
    const store = makeStore()
    await store.refresh()
    expect(await store.setDirect(ACCOUNT, UNNAMED.room_id, false)).toEqual({
      ok: false,
      message: 'Could not change direct message: homeserver said no',
    })
    expect(isLikelyDm(store.rooms.value[0])).toBe(true)
  })

  it('a change refresh with nothing in flight reads at once', async () => {
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED] })
      }),
    )
    const store = makeStore()
    await store.refreshAfterChange()
    expect(listCalls).toBe(1)
  })

  it('leaves a room through M19b, hides it immediately, and refreshes authoritative rooms', async () => {
    let leaveCalls = 0
    let listCalls = 0
    let listedRooms = [NAMED]
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: listedRooms })
      }),
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/leave`,
        () => {
          leaveCalls += 1
          return HttpResponse.json({ data: {} })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    expect(store.rooms.value).toEqual([NAMED])

    const result = await store.leaveRoom(ACCOUNT, NAMED.room_id)

    expect(result).toEqual({ ok: true })
    expect(leaveCalls).toBe(1)
    expect(listCalls).toBe(2)
    // The immediate refresh can race sync and still return the room. Keep it
    // hidden locally once the leave mutation itself has succeeded.
    expect(store.rooms.value).toEqual([])

    // If the same room id appears on a later refresh without an intervening
    // absence, treat that as a legitimate rejoin and show it again.
    await store.refresh()
    expect(store.rooms.value).toEqual([NAMED])

    listedRooms = []
    await store.refresh()
    expect(store.rooms.value).toEqual([])

    listedRooms = [NAMED]
    await store.refresh()
    expect(store.rooms.value).toEqual([NAMED])
  })

  it('returns a recoverable message when forgetting fails', async () => {
    server.use(
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/forget`,
        () =>
          HttpResponse.json(
            {
              error: {
                code: 'bad_request',
                message: "room isn't left or banned",
              },
            },
            { status: 400 },
          ),
      ),
    )
    const store = makeStore()

    const result = await store.forgetRoom(ACCOUNT, NAMED.room_id)

    expect(result).toEqual({
      ok: false,
      message: "room isn't left or banned",
    })
    expect(store.error.value).toBeNull()
  })

  it('joins a room through M19c and refreshes authoritative rooms', async () => {
    let joinBody: unknown = null
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED] })
      }),
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/join`,
        async ({ request }) => {
          joinBody = await request.json()
          return HttpResponse.json({ data: { room_id: NAMED.room_id } })
        },
      ),
    )
    const store = makeStore()

    const result = await store.joinRoom(ACCOUNT, '#ops:hs', ['hs', 'backup'])

    expect(result).toEqual({ ok: true, roomId: NAMED.room_id })
    expect(joinBody).toEqual({
      room_id_or_alias: '#ops:hs',
      server_names: ['hs', 'backup'],
    })
    expect(listCalls).toBe(1)
    expect(store.rooms.value).toEqual([NAMED])
  })

  it('knocks on a room through M19c with an optional reason', async () => {
    let knockBody: unknown = null
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => HttpResponse.json({ data: [] })),
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/knock`,
        async ({ request }) => {
          knockBody = await request.json()
          return HttpResponse.json({ data: { room_id: '!private:hs' } })
        },
      ),
    )
    const store = makeStore()

    const result = await store.knockRoom(ACCOUNT, '#private:hs', 'let me in', [
      'hs',
    ])

    expect(result).toEqual({ ok: true, roomId: '!private:hs' })
    expect(knockBody).toEqual({
      room_id_or_alias: '#private:hs',
      reason: 'let me in',
      server_names: ['hs'],
    })
  })

  it('creates a room through M19c and refreshes authoritative rooms', async () => {
    let createBody: unknown = null
    let listCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        listCalls += 1
        return HttpResponse.json({ data: [NAMED] })
      }),
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms`,
        async ({ request }) => {
          createBody = await request.json()
          return HttpResponse.json({ data: { room_id: NAMED.room_id } })
        },
      ),
    )
    const store = makeStore()

    const result = await store.createRoom(ACCOUNT, {
      name: 'Ops',
      topic: 'Runbooks',
      invite: ['@bob:hs'],
      is_direct: false,
      public: false,
      preset: 'private_chat',
      encrypted: true,
    })

    expect(result).toEqual({ ok: true, roomId: NAMED.room_id })
    expect(createBody).toEqual({
      name: 'Ops',
      topic: 'Runbooks',
      invite: ['@bob:hs'],
      is_direct: false,
      public: false,
      preset: 'private_chat',
      encrypted: true,
    })
    expect(listCalls).toBe(1)
    expect(store.rooms.value).toHaveLength(1)
    expect(store.rooms.value[0]).toMatchObject({
      ...NAMED,
      topic: 'Runbooks',
    })
  })

  it('keeps create-room metadata while sync catches up to the room name', async () => {
    const createdRoom = {
      account_id: ACCOUNT,
      account_user_id: '@me:example.org',
      room_id: '!created:hs',
      name: null,
      topic: null,
      canonical_alias: null,
      last_activity_ts: 300,
      notification_count: 0,
      highlight_count: 0,
    }
    let memberCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [createdRoom] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({
            data: [
              { user_id: '@me:example.org', membership: 'join' },
              {
                user_id: '@bob:example.org',
                membership: 'join',
                display_name: 'Bob',
              },
            ],
          })
        },
      ),
      http.post(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms`, () =>
        HttpResponse.json({ data: { room_id: createdRoom.room_id } }),
      ),
    )
    const store = makeStore()

    const result = await store.createRoom(ACCOUNT, {
      name: 'Project',
      topic: 'Launch planning',
      invite: ['@bob:example.org'],
      is_direct: false,
      public: false,
      preset: 'private_chat',
      encrypted: true,
    })

    expect(result).toEqual({ ok: true, roomId: createdRoom.room_id })
    expect(store.rooms.value[0]).toMatchObject({
      room_id: createdRoom.room_id,
      name: 'Project',
      topic: 'Launch planning',
    })
    expect(isLikelyDm(store.rooms.value[0])).toBe(false)
    expect(roomTitle(store.rooms.value[0], store.titles.value)).toBe('Project')
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(memberCalls).toBe(0)
  })

  it('creates a DM through M19c and surfaces errors without retrying', async () => {
    let dmCalls = 0
    let dmBody: unknown = null
    server.use(
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`,
        async ({ request }) => {
          dmCalls += 1
          dmBody = await request.json()
          return HttpResponse.json(
            { error: { code: 'forbidden', message: 'blocked' } },
            { status: 403 },
          )
        },
      ),
    )
    const store = makeStore()

    const result = await store.createDm(ACCOUNT, '@bob:hs')

    expect(result).toEqual({
      ok: false,
      message: 'blocked',
      code: 'forbidden',
    })
    expect(dmBody).toEqual({ user_id: '@bob:hs' })
    expect(dmCalls).toBe(1)
    expect(store.error.value).toBe('blocked')
  })

  it('reads the peer avatar for a named direct room, but not for a room that is not direct or has an avatar', async () => {
    // A bridge portal or another client often names a DM; its row still
    // shows the other person's picture when the room has none of its own.
    const namedDirect = {
      ...NAMED,
      room_id: '!named-dm:hs',
      is_direct: true,
    }
    const unnamedPlain = {
      ...UNNAMED,
      room_id: '!plain:hs',
      is_direct: false,
      display_name: 'Alice, Carol',
    }
    const pictured = {
      ...UNNAMED,
      room_id: '!pictured-dm:hs',
      avatar_url: 'mxc://hs/room',
    }
    const memberCalls: string[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [namedDirect, unnamedPlain, pictured, UNNAMED],
        }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        ({ params }) => {
          memberCalls.push(String(params.roomId))
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    for (const room of store.rooms.value) {
      store.hydrateDmAvatar(room)
    }

    await vi.waitFor(() => {
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob')
      expect(store.dmAvatar(roomKey(namedDirect))).toBe('mxc://hs/bob')
    })
    expect(memberCalls.sort()).toEqual(['!dm:hs', '!named-dm:hs'])
    expect(store.titles.value.get(roomKey(unnamedPlain))).toBe('Alice, Carol')
    expect(store.dmAvatar(roomKey(unnamedPlain))).toBeNull()
    expect(store.dmAvatar(roomKey(pictured))).toBeNull()
  })

  it("re-reads a rendered DM row's peer avatar when their membership changes", async () => {
    // The production report: the peer changed their avatar, the open room
    // showed the new one, and the row kept the old one for the session.
    let avatar = 'mxc://hs/bob'
    let memberCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({
            data: [DM_MEMBERS[0], { ...DM_MEMBERS[1], avatar_url: avatar }],
          })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob'),
    )

    avatar = 'mxc://hs/bob-new'
    store.noteTimelineEvent(
      liveMember('$avatar', '@bob:example.org', 'mxc://hs/bob-new'),
    )
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob-new'),
    )
    expect(memberCalls).toBe(2)
  })

  it("re-reads on a member event only for a row that asked, and not for the account's own", async () => {
    let memberCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    // A bridge refreshing contact profiles touches every portal DM: a row
    // that has not rendered asks when it does, not now.
    store.noteTimelineEvent(liveMember('$one', '@bob:example.org', null))
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(memberCalls).toBe(0)

    store.hydrateDmAvatar(held(store, UNNAMED))
    await vi.waitFor(() => expect(memberCalls).toBe(1))
    // The account's own avatar is not the row's.
    store.noteTimelineEvent(
      liveMember('$two', '@me:example.org', 'mxc://hs/me-new'),
    )
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(memberCalls).toBe(1)
  })

  it('drops a DM avatar read overtaken by a membership change', async () => {
    let releaseFirst = () => {}
    const firstHeld = new Promise<void>((resolve) => (releaseFirst = resolve))
    let memberCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        async () => {
          memberCalls += 1
          if (memberCalls === 1) {
            // Read before the change, answered after it.
            await firstHeld
            return HttpResponse.json({ data: DM_MEMBERS })
          }
          return HttpResponse.json({
            data: [
              DM_MEMBERS[0],
              { ...DM_MEMBERS[1], avatar_url: 'mxc://hs/bob-new' },
            ],
          })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.hydrateDmAvatar(held(store, UNNAMED))
    await vi.waitFor(() => expect(memberCalls).toBe(1))
    store.noteTimelineEvent(
      liveMember('$avatar', '@bob:example.org', 'mxc://hs/bob-new'),
    )
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob-new'),
    )

    releaseFirst()
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob-new')
  })

  it('holds DM avatar reads while a room page loads', async () => {
    let memberCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        () => {
          memberCalls += 1
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    const release = store.holdPreviews()
    store.hydrateDmAvatar(held(store, UNNAMED))
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(memberCalls).toBe(0)

    release()
    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob'),
    )
    expect(memberCalls).toBe(1)
  })

  it('drops a queued DM avatar read when its row unmounts (issue #992)', async () => {
    // A fast scroll mounts and unmounts many rows while reads are held or
    // capped. Only the rows still mounted should be read.
    const dms = Array.from({ length: 3 }, (_, index) => ({
      ...UNNAMED,
      room_id: `!dm${index}:hs`,
    }))
    const asked: string[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => HttpResponse.json({ data: dms })),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        ({ params }) => {
          asked.push(String(params.roomId))
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    const [scrolledPast, onScreen, scrolledBack] = store.rooms.value
    const hold = store.holdPreviews()
    store.hydrateDmAvatar(scrolledPast)()
    const releaseOnScreen = store.hydrateDmAvatar(onScreen)
    store.hydrateDmAvatar(scrolledBack)()
    // Scrolled back into view: its row asks again.
    store.hydrateDmAvatar(scrolledBack)
    hold()

    await vi.waitFor(() => expect(asked).toHaveLength(2))
    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(asked.sort()).toEqual(['!dm1:hs', '!dm2:hs'])
    expect(store.dmAvatar(roomKey(onScreen))).toBe('mxc://hs/bob')
    expect(store.dmAvatar(roomKey(scrolledPast))).toBeNull()
    // Unmounting after the read started changes nothing.
    releaseOnScreen()
    expect(store.dmAvatar(roomKey(onScreen))).toBe('mxc://hs/bob')
  })

  it('keeps a queued DM avatar read while another view of the room is mounted', async () => {
    // The row and Room Information both ask for the same DM; the row
    // scrolling away must not drop the panel's read.
    const asked: string[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        ({ params }) => {
          asked.push(String(params.roomId))
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    const hold = store.holdPreviews()
    const releaseRow = store.hydrateDmAvatar(held(store, UNNAMED))
    store.hydrateDmAvatar(held(store, UNNAMED))
    releaseRow()
    // A release is idempotent: a second call is not another unmount.
    releaseRow()
    hold()

    await vi.waitFor(() =>
      expect(store.dmAvatar(roomKey(UNNAMED))).toBe('mxc://hs/bob'),
    )
    expect(asked).toEqual([UNNAMED.room_id])
  })

  it('reads at most four DM avatars at once', async () => {
    const dms = Array.from({ length: 6 }, (_, index) => ({
      ...UNNAMED,
      room_id: `!dm${index}:hs`,
    }))
    let inFlight = 0
    let peak = 0
    let answered = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => HttpResponse.json({ data: dms })),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
        async () => {
          inFlight += 1
          peak = Math.max(peak, inFlight)
          await new Promise((resolve) => setTimeout(resolve, 10))
          inFlight -= 1
          answered += 1
          return HttpResponse.json({ data: DM_MEMBERS })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    for (const room of store.rooms.value) {
      store.hydrateDmAvatar(room)
    }
    await vi.waitFor(() => expect(answered).toBe(6))
    expect(peak).toBe(4)
  })

  it('reuses an existing unnamed DM that is missing from m.direct', async () => {
    const unmarked = {
      ...UNNAMED,
      room_id: '!old-dm:hs',
      is_direct: false,
    }
    let dmCalls = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [unmarked] }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(unmarked.room_id)}/members`,
        () =>
          HttpResponse.json({
            data: [
              {
                user_id: '@me:example.org',
                membership: 'join',
                display_name: 'Me',
              },
              {
                user_id: '@bob:example.org',
                membership: 'join',
                display_name: 'Bob',
              },
            ],
          }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(unmarked.room_id)}/metadata`,
        () =>
          HttpResponse.json({
            data: {
              encryption: {
                status: 'available',
                content: { algorithm: 'm.megolm.v1.aes-sha2' },
              },
            },
          }),
      ),
      http.post(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`, () => {
        dmCalls += 1
        return HttpResponse.json({ data: { room_id: '!new-dm:hs' } })
      }),
    )
    const store = makeStore()

    await store.refresh()
    const result = await store.createDm(ACCOUNT, '@bob:example.org')

    expect(result).toEqual({ ok: true, roomId: unmarked.room_id })
    expect(dmCalls).toBe(0)
  })

  it.each([
    {
      encrypted: undefined,
      encryption: { status: 'unknown', absence_confirmed_at: null },
      reuse: true,
    },
    {
      encrypted: false,
      encryption: { status: 'unknown', absence_confirmed_at: null },
      reuse: false,
    },
    {
      encrypted: undefined,
      reuse: true,
      encryption: {
        status: 'available',
        content: { algorithm: 'm.megolm.v1.aes-sha2' },
      },
    },
    {
      encrypted: undefined,
      reuse: true,
      encryption: {
        status: 'unknown',
        absence_confirmed_at: 123,
      },
    },
    {
      encrypted: false,
      reuse: true,
      encryption: {
        status: 'unknown',
        absence_confirmed_at: 123,
      },
    },
  ])(
    'checks DM encryption for preference $encrypted ($encryption)',
    async ({ encrypted, encryption, reuse }) => {
      let createCalls = 0
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () =>
          HttpResponse.json({ data: [UNNAMED] }),
        ),
        http.get(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(UNNAMED.room_id)}/members`,
          () =>
            HttpResponse.json({
              data: [
                {
                  user_id: '@me:example.org',
                  membership: 'join',
                  display_name: 'Me',
                },
                {
                  user_id: '@bob:example.org',
                  membership: 'join',
                  display_name: 'Bob',
                },
              ],
            }),
        ),
        http.get(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(UNNAMED.room_id)}/metadata`,
          () => HttpResponse.json({ data: { encryption } }),
        ),
        http.post(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`, () => {
          createCalls += 1
          return HttpResponse.json({ data: { room_id: '!new-dm:hs' } })
        }),
        http.post(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms`, () => {
          createCalls += 1
          return HttpResponse.json({ data: { room_id: '!new-dm:hs' } })
        }),
      )
      const store = makeStore()

      await store.refresh()
      const result = await store.createDm(
        ACCOUNT,
        '@bob:example.org',
        encrypted,
      )

      expect(createCalls).toBe(0)
      expect(result).toMatchObject(
        reuse
          ? { ok: true, roomId: UNNAMED.room_id }
          : {
              ok: false,
              code: 'dm_encryption_unknown',
              existingRoomId: UNNAMED.room_id,
            },
      )
    },
  )

  it('creates an encrypted DM when the user explicitly proceeds past unknown encryption', async () => {
    const peer = '@bob:example.org'
    const created = '!new-dm:hs'
    const encryptedRequests: unknown[] = []
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: DM_MEMBERS }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/metadata`,
        () =>
          HttpResponse.json({
            data: {
              encryption: { status: 'unknown', absence_confirmed_at: null },
            },
          }),
      ),
      http.post(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`,
        async ({ request }) => {
          encryptedRequests.push(await request.json())
          return HttpResponse.json({ data: { room_id: created } })
        },
      ),
    )
    const store = makeStore()
    await store.refresh()
    expect(await store.createDm(ACCOUNT, peer, true)).toMatchObject({
      ok: false,
      code: 'dm_encryption_unknown',
    })
    expect(encryptedRequests).toEqual([])

    const start = store.createDm(ACCOUNT, peer, true, {
      allowUnknownEncryption: true,
    })
    expect(store.isStartingDm(ACCOUNT, peer)).toBe(true)
    expect(await store.createDm(ACCOUNT, peer, true)).toMatchObject({
      ok: false,
    })
    expect(await start).toEqual({ ok: true, roomId: created })
    expect(store.isStartingDm(ACCOUNT, peer)).toBe(false)
    expect(encryptedRequests).toEqual([{ user_id: peer }])
  })

  it('prefers a confirmed encrypted DM when a shortcut has multiple existing chats', async () => {
    const encryptedDm = { ...UNNAMED, room_id: '!encrypted:hs' }
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [UNNAMED, encryptedDm] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: DM_MEMBERS }),
      ),
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/metadata`,
        ({ params }) =>
          HttpResponse.json({
            data: {
              encryption:
                params.roomId === encryptedDm.room_id
                  ? {
                      status: 'available',
                      content: { algorithm: 'm.megolm.v1.aes-sha2' },
                    }
                  : { status: 'unknown', absence_confirmed_at: 123 },
            },
          }),
      ),
    )

    const store = makeStore()
    await store.refresh()
    expect(await store.createDm(ACCOUNT, '@bob:example.org')).toEqual({
      ok: true,
      roomId: encryptedDm.room_id,
    })
  })

  it('surfaces a list-fetch error', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json(
          { error: { code: 'internal', message: 'database unavailable' } },
          { status: 500 },
        ),
      ),
    )
    const store = makeStore()
    await store.refresh()

    expect(store.error.value).toBe('database unavailable')
    expect(store.loading.value).toBe(false)
  })

  it('hydrates unread counts from room summaries', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [{ ...NAMED, notification_count: 4, highlight_count: 1 }],
        }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    const key = roomKey(NAMED)
    expect(store.unreadCount(key)).toBe(4)
    expect([...store.unreadKeys.value]).toEqual([key])
    expect(store.unreadTotal.value).toBe(4)
  })

  it('applies live unread count updates per room', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    const key = roomKey(NAMED)

    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 2, 0)
    expect(store.unreadCount(key)).toBe(2)
    expect(store.unreadKeys.value.has(key)).toBe(true)

    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)
    expect(store.unreadCount(key)).toBe(0)
    expect(store.unreadKeys.value.has(key)).toBe(false)
  })

  it('unreadTotal sums notification counts across rooms and keeps growing within one room (ADR 0080)', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    expect(store.unreadTotal.value).toBe(0)

    // Unlike `unreadKeys.size`, further messages in an already-unread room
    // keep raising the total instead of sticking at 1.
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 1, 0)
    expect(store.unreadTotal.value).toBe(1)
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 3, 0)
    expect(store.unreadTotal.value).toBe(3)

    // A second room's count adds on top of the first's.
    store.noteUnreadCounts(ACCOUNT, UNNAMED.room_id, 2, 0)
    expect(store.unreadTotal.value).toBe(5)

    // Reading one room back down subtracts only its own share.
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)
    expect(store.unreadTotal.value).toBe(2)
  })

  it('hydrates activity from a room with unread messages but no notifications (issue #1310)', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({
          data: [
            { ...NAMED, notification_count: 0, unread_message_count: 5 },
            { ...UNNAMED, notification_count: 2, unread_message_count: 2 },
          ],
        }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()

    const muted = roomKey(NAMED)
    const notifying = roomKey(UNNAMED)
    expect(store.unreadMessageCount(muted)).toBe(5)
    expect([...store.activityKeys.value]).toEqual([muted])
    // A notifying room is unread, not activity: the two sets never overlap.
    expect([...store.unreadKeys.value]).toEqual([notifying])
    // Activity never reaches the app-icon total.
    expect(store.unreadTotal.value).toBe(2)
  })

  it('applies live and optimistic activity per room (issue #1310)', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED, UNNAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    const key = roomKey(NAMED)

    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0, 3)
    expect(store.unreadMessageCount(key)).toBe(3)
    expect(store.activityKeys.value.has(key)).toBe(true)
    expect(store.unreadKeys.value.has(key)).toBe(false)

    // The room starts notifying: it moves from activity to unread.
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 1, 0, 4)
    expect(store.activityKeys.value.has(key)).toBe(false)
    expect(store.unreadKeys.value.has(key)).toBe(true)

    // Back to activity only, then read. An optimistic read passes no message
    // count, and that clears it.
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0, 4)
    expect(store.activityKeys.value.has(key)).toBe(true)
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)
    expect(store.unreadMessageCount(key)).toBe(0)
    expect(store.activityKeys.value.has(key)).toBe(false)
  })

  describe('image pack rooms (ADR 0156)', () => {
    const PACKS = {
      ...NAMED,
      room_id: '!packs:hs',
      name: 'My emoji and stickers',
      room_type: 'com.beeper.image_pack',
      notification_count: 4,
      highlight_count: 1,
      unread_message_count: 6,
    }
    const SPACE = { ...NAMED, room_id: '!space:hs', room_type: 'm.space' }
    const serve = (...data: unknown[]) =>
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () => HttpResponse.json({ data })),
      )
    const ids = (rooms: readonly RoomDto[]) => rooms.map((r) => r.room_id)

    it.each([
      'com.beeper.image_pack',
      'm.image_pack',
      'fi.mau.msc2545.image_pack',
    ])('keeps a %s room in `rooms` and out of `listedRooms`', async (type) => {
      serve(NAMED, { ...PACKS, room_type: type }, SPACE)
      const store = makeStore()
      await store.refresh()
      expect(ids(store.rooms.value)).toEqual([
        NAMED.room_id,
        PACKS.room_id,
        SPACE.room_id,
      ])
      expect(ids(store.listedRooms.value)).toEqual([
        NAMED.room_id,
        SPACE.room_id,
      ])
      expect(
        store.rooms.value
          .filter((room) => store.isHiddenRoom(ACCOUNT, room.room_id))
          .map((room) => room.room_id),
      ).toEqual([PACKS.room_id])
      // The same room in another account is that account's own row.
      expect(store.isHiddenRoom('other', PACKS.room_id)).toBe(false)
    })

    it('lists the same array when there is nothing to hide', async () => {
      serve(NAMED, SPACE)
      const store = makeStore()
      await store.refresh()
      expect(store.listedRooms.value).toBe(store.rooms.value)
    })

    it('leaves them out of every unread total, from a list read or live', async () => {
      serve({ ...NAMED, notification_count: 2 }, PACKS)
      const store = makeStore()
      // Before any row says what the room is.
      store.noteUnreadCounts(ACCOUNT, PACKS.room_id, 3, 0, 3)
      await store.refresh()
      const expectHidden = () => {
        expect(store.unreadCount(roomKey(PACKS))).toBe(0)
        expect(store.unreadMessageCount(roomKey(PACKS))).toBe(0)
        expect([...store.unreadKeys.value]).toEqual([roomKey(NAMED)])
        expect(store.activityKeys.value.size).toBe(0)
        expect(store.unreadTotal.value).toBe(2)
      }
      expectHidden()
      store.noteUnreadCounts(ACCOUNT, PACKS.room_id, 9, 0, 9)
      expectHidden()
      store.noteUnreadCounts(ACCOUNT, PACKS.room_id, 0, 0, 9)
      expectHidden()
    })

    it('does not take one shared with a single person for a DM', async () => {
      serve({ ...PACKS, name: null })
      const member = (user_id: string) => ({
        user_id,
        membership: 'join',
        display_name: null,
      })
      server.use(
        http.get(
          `${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`,
          () =>
            HttpResponse.json({
              data: [member('@me:example.org'), member('@bob:example.org')],
            }),
        ),
        http.get(
          `${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/metadata`,
          () =>
            HttpResponse.json({ data: { encryption: { status: 'absent' } } }),
        ),
        http.post(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/dm`, () =>
          HttpResponse.json({ data: { room_id: '!new-dm:hs' } }),
        ),
      )
      const store = makeStore()
      await store.refresh()
      expect(await store.createDm(ACCOUNT, '@bob:example.org')).toEqual({
        ok: true,
        roomId: '!new-dm:hs',
      })
    })

    it('reads no list again for activity in one', async () => {
      let reads = 0
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () => {
          reads += 1
          return HttpResponse.json({ data: [PACKS] })
        }),
      )
      const store = makeStore()
      await store.refresh()
      store.noteUnreadCounts(ACCOUNT, PACKS.room_id, 1, 0, 1)
      store.noteTimelineEvent(
        liveMessage('$e', '@bob:example.org', 500, PACKS.room_id),
      )
      await new Promise((resolve) => setTimeout(resolve, 0))
      expect(reads).toBe(1)
    })
  })

  describe('counts set while older rows are around (#1601)', () => {
    const DM = {
      ...UNNAMED,
      name: 'DM',
      notification_count: 2,
      highlight_count: 1,
      unread_message_count: 2,
    }
    const MUTED = { ...NAMED, unread_message_count: 5 }

    /** Serve `rows()`, as each request found it, when the test releases it. */
    function heldLists(rows: () => unknown[]): (() => void)[] {
      const releases: (() => void)[] = []
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, async () => {
          const data = rows()
          await new Promise<void>((resolve) => releases.push(resolve))
          return HttpResponse.json({ data })
        }),
      )
      return releases
    }

    async function refreshed(
      store: ReturnType<typeof makeStore>,
      releases: (() => void)[],
      during: () => void = () => {},
    ) {
      const read = store.refresh()
      await vi.waitFor(() => expect(releases).toHaveLength(1))
      during()
      releases.shift()!()
      await read
    }

    it('keeps a clear that a list read in flight does not know about', async () => {
      const releases = heldLists(() => [MUTED, DM])
      const store = makeStore()
      await refreshed(store, releases)
      expect(store.unreadMessageCount(roomKey(NAMED))).toBe(5)
      expect(store.unreadTotal.value).toBe(2)

      await refreshed(store, releases, () => {
        store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)
        store.noteUnreadCounts(ACCOUNT, UNNAMED.room_id, 0, 0)
      })
      expect(store.unreadMessageCount(roomKey(NAMED))).toBe(0)
      expect(store.activityKeys.value.size).toBe(0)
      expect(store.unreadCount(roomKey(UNNAMED))).toBe(0)
      expect(store.unreadKeys.value.size).toBe(0)
      expect(store.unreadTotal.value).toBe(0)
    })

    it('keeps a rise too, and still takes the other rooms from the response', async () => {
      let rows: unknown[] = [NAMED, DM]
      const releases = heldLists(() => rows)
      const store = makeStore()
      await refreshed(store, releases)

      rows = [NAMED, { ...DM, notification_count: 7 }]
      await refreshed(store, releases, () =>
        store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 3, 0, 3),
      )
      expect(store.unreadCount(roomKey(NAMED))).toBe(3)
      expect(store.unreadCount(roomKey(UNNAMED))).toBe(7)
      expect(store.unreadTotal.value).toBe(10)
    })

    it('lets a list read issued after the clear set the counts', async () => {
      const releases = heldLists(() => [MUTED])
      const store = makeStore()
      await refreshed(store, releases)
      store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)

      // An unread thread keeps the room unread on the server (ADR 0096), so
      // the optimistic clear must not outlive the next read.
      await refreshed(store, releases)
      expect(store.unreadMessageCount(roomKey(NAMED))).toBe(5)
    })

    it('takes the count from the read that a count for an unlisted room starts', async () => {
      const releases = heldLists(() => [{ ...NAMED, notification_count: 3 }])
      const store = makeStore()
      store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 1, 0, 1)
      await vi.waitFor(() => expect(releases).toHaveLength(1))
      releases.shift()!()
      await vi.waitFor(() => expect(store.rooms.value).toHaveLength(1))
      expect(store.unreadCount(roomKey(NAMED))).toBe(3)
      expect(store.unreadTotal.value).toBe(3)
    })

    it('keeps a count for a room that a read in flight does not list yet', async () => {
      const releases = heldLists(() => [NAMED])
      const store = makeStore()
      await refreshed(store, releases)

      await refreshed(store, releases, () =>
        store.noteUnreadCounts(ACCOUNT, UNNAMED.room_id, 2, 0, 2),
      )
      expect(store.unreadCount(roomKey(UNNAMED))).toBe(2)
      expect(store.unreadKeys.value.has(roomKey(UNNAMED))).toBe(true)
      expect(store.unreadTotal.value).toBe(2)

      // A read issued after it that still omits the room is the newer word.
      await refreshed(store, releases)
      expect(store.unreadCount(roomKey(UNNAMED))).toBe(0)
      expect(store.unreadTotal.value).toBe(0)
    })

    it('drops a late count for a room that was just left', async () => {
      const releases = heldLists(() => [NAMED, DM])
      server.use(
        http.post(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(UNNAMED.room_id)}/leave`,
          () => HttpResponse.json({ data: null }),
        ),
      )
      const store = makeStore()
      await refreshed(store, releases)

      const leaving = store.leaveRoom(ACCOUNT, UNNAMED.room_id)
      await vi.waitFor(() => expect(releases).toHaveLength(1))
      store.noteUnreadCounts(ACCOUNT, UNNAMED.room_id, 4, 0, 4)
      releases.shift()!()
      await leaving
      expect(store.unreadCount(roomKey(UNNAMED))).toBe(0)
      expect(store.unreadTotal.value).toBe(0)
    })

    it('leaving a room does not bring back what was cleared in the others', async () => {
      let listCalls = 0
      server.use(
        http.get(`${BASE_URL}/v1/rooms`, () => {
          listCalls += 1
          // The read that follows the leave fails, so it cannot repair the
          // counts of the rooms that stay.
          return listCalls === 1
            ? HttpResponse.json({ data: [MUTED, DM] })
            : HttpResponse.json(
                { error: { code: 'internal', message: 'down' } },
                { status: 500 },
              )
        }),
        http.post(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(UNNAMED.room_id)}/leave`,
          () => HttpResponse.json({ data: null }),
        ),
      )
      const store = makeStore()
      await store.refresh()
      store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0)

      await store.leaveRoom(ACCOUNT, UNNAMED.room_id)
      expect(store.rooms.value.map((room) => room.room_id)).toEqual([
        NAMED.room_id,
      ])
      expect(store.unreadMessageCount(roomKey(NAMED))).toBe(0)
      expect(store.activityKeys.value.size).toBe(0)
      // The room left takes its own counts with it.
      expect(store.unreadKeys.value.size).toBe(0)
      expect(store.unreadTotal.value).toBe(0)
    })
  })

  it('leaves the activity set alone when a count change keeps its membership', async () => {
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: [NAMED] }),
      ),
      http.get(`${BASE_URL}/v1/accounts/:accountId/rooms/:roomId/members`, () =>
        HttpResponse.json({ data: [] }),
      ),
    )
    const store = makeStore()
    await store.refresh()
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0, 1)
    const before = store.activityKeys.value
    // The room list filters on this set, so a write that changes nothing
    // must not hand it a new set and re-run the filter.
    store.noteUnreadCounts(ACCOUNT, NAMED.room_id, 0, 0, 2)
    expect(store.activityKeys.value).toBe(before)
  })
})

/**
 * A live state event as `/v1/ws` delivers it. Content shapes are the ones a
 * real homeserver was observed sending (M19-W6), not invented for the test.
 */
function stateEvent(type: string, content: unknown) {
  return {
    event_id: `$${type}:hs`,
    account_id: ACCOUNT,
    room_id: NAMED.room_id,
    sender: '@me:example.org',
    type,
    state_key: '',
    origin_ts: 50,
    content,
  } as unknown as Parameters<
    ReturnType<typeof makeStore>['noteTimelineEvent']
  >[0]
}

describe('a leave or forget axon timed out on (ADR 0121 step 4)', () => {
  const ROOM_PATH = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}`
  /** The whole pending window: every refresh delay, end to end. */
  const WINDOW_MS = PENDING_MEMBERSHIP_REFRESH_DELAYS_MS.reduce(
    (sum, ms) => sum + ms,
    0,
  )

  afterEach(() => {
    vi.useRealTimers()
  })

  function gatewayTimeout(verb: string) {
    return HttpResponse.json(
      {
        error: {
          code: 'gateway_timeout',
          message: `${verb} timed out after 30s`,
        },
      },
      { status: 504 },
    )
  }

  /** `/v1/rooms` listing `listed()`, and a leave and forget that answer 504. */
  function useTimedOutMembership(listed: () => unknown[]) {
    const calls = { list: 0, leave: 0, forget: 0 }
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () => {
        calls.list += 1
        return HttpResponse.json({ data: listed() })
      }),
      http.post(`${ROOM_PATH}/leave`, () => {
        calls.leave += 1
        return gatewayTimeout('leave')
      }),
      http.post(`${ROOM_PATH}/forget`, () => {
        calls.forget += 1
        return gatewayTimeout('forget')
      }),
    )
    return calls
  }

  it('reports a 504 from leave as pending, not as a failure', async () => {
    useTimedOutMembership(() => [NAMED])
    const store = makeStore()
    await store.refresh()

    const result = await store.leaveRoom(ACCOUNT, NAMED.room_id)

    expect(result).toEqual({
      ok: false,
      pending: true,
      message: LEAVE_PENDING_MESSAGE,
    })
    // Nothing for the app-wide error banner, and the room stays: the leave
    // may yet fail, and only the room list can say that it went through.
    expect(store.error.value).toBeNull()
    expect(store.rooms.value).toEqual([NAMED])
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('leave')
  })

  it('keeps a 502 from leave a failure', async () => {
    server.use(
      http.post(`${ROOM_PATH}/leave`, () =>
        HttpResponse.json(
          { error: { code: 'upstream_error', message: 'homeserver said no' } },
          { status: 502 },
        ),
      ),
    )
    const store = makeStore()

    const result = await store.leaveRoom(ACCOUNT, NAMED.room_id)

    expect(result).toEqual({ ok: false, message: 'homeserver said no' })
    // Whoever asked reports it, so the app-wide banner does not repeat it.
    expect(store.error.value).toBeNull()
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()
  })

  it('does not send the leave again while it is pending', async () => {
    const calls = useTimedOutMembership(() => [NAMED])
    const store = makeStore()

    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    const again = await store.leaveRoom(ACCOUNT, NAMED.room_id)

    expect(again).toEqual({
      ok: false,
      pending: true,
      message: LEAVE_PENDING_MESSAGE,
    })
    expect(calls.leave).toBe(1)
  })

  it('lets a retry through once the first refresh step has passed', async () => {
    vi.useFakeTimers()
    const calls = useTimedOutMembership(() => [NAMED])
    const store = makeStore()
    await store.refresh()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)

    await vi.advanceTimersByTimeAsync(PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[0])
    // The 504 may have come from a proxy before axon saw the call, so a
    // deliberate second leave goes out now...
    const retry = await store.leaveRoom(ACCOUNT, NAMED.room_id)
    expect(retry).toEqual({
      ok: false,
      pending: true,
      message: LEAVE_PENDING_MESSAGE,
    })
    expect(calls.leave).toBe(2)

    // ...and its own 504 starts the window over, holding back a third.
    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    expect(calls.leave).toBe(2)
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('leave')
  })

  it('keeps a pending leave going when a later forget times out too', async () => {
    vi.useFakeTimers()
    let listed: unknown[] = [NAMED]
    const calls = useTimedOutMembership(() => listed)
    const store = makeStore()
    await store.refresh()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    await store.forgetRoom(ACCOUNT, NAMED.room_id)
    const before = calls.list

    // The room is still listed, so the leave is what the user is shown.
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('leave')
    await vi.advanceTimersByTimeAsync(PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[0])
    expect(calls.list).toBe(before + 1)

    listed = []
    await vi.advanceTimersByTimeAsync(PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[1])
    expect(calls.list).toBe(before + 2)
    // The leave landed; the forget is still being waited out.
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('forget')
  })

  it('refreshes the room list until the room is gone, then stops', async () => {
    vi.useFakeTimers()
    let listed: unknown[] = [NAMED]
    const calls = useTimedOutMembership(() => listed)
    const store = makeStore()
    await store.refresh()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    const before = calls.list

    await vi.advanceTimersByTimeAsync(PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[0])
    expect(calls.list).toBe(before + 1)
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('leave')

    // The homeserver finished, and the next refresh no longer lists the room.
    listed = []
    await vi.advanceTimersByTimeAsync(PENDING_MEMBERSHIP_REFRESH_DELAYS_MS[1])
    expect(calls.list).toBe(before + 2)
    expect(store.rooms.value).toEqual([])
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()

    await vi.advanceTimersByTimeAsync(WINDOW_MS)
    expect(calls.list).toBe(before + 2)
  })

  it('ends after the last refresh, and then a leave is sent again', async () => {
    vi.useFakeTimers()
    const calls = useTimedOutMembership(() => [NAMED])
    const store = makeStore()
    await store.refresh()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    const before = calls.list

    await vi.advanceTimersByTimeAsync(WINDOW_MS)

    expect(calls.list).toBe(
      before + PENDING_MEMBERSHIP_REFRESH_DELAYS_MS.length,
    )
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()
    // Still listed: the leave may have failed, and trying again is the
    // user's call.
    await store.leaveRoom(ACCOUNT, NAMED.room_id)
    expect(calls.leave).toBe(2)
  })

  it('holds a pending forget for the window without refreshing', async () => {
    vi.useFakeTimers()
    const calls = useTimedOutMembership(() => [])
    const store = makeStore()

    const result = await store.forgetRoom(ACCOUNT, NAMED.room_id)
    expect(result).toEqual({
      ok: false,
      pending: true,
      message: FORGET_PENDING_MESSAGE,
    })
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBe('forget')
    await store.forgetRoom(ACCOUNT, NAMED.room_id)
    expect(calls.forget).toBe(1)

    await vi.advanceTimersByTimeAsync(WINDOW_MS)

    // A forget changes nothing the room list shows, so there is nothing to
    // refresh for.
    expect(calls.list).toBe(0)
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()
  })

  it('ends a pending leave on an answer to a later forget', async () => {
    const calls = useTimedOutMembership(() => [])
    server.use(
      http.post(`${ROOM_PATH}/forget`, () => {
        calls.forget += 1
        return HttpResponse.json({ data: {} })
      }),
    )
    const store = makeStore()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)

    const result = await store.forgetRoom(ACCOUNT, NAMED.room_id)

    // A pending leave does not hold back a forget, and the forget's answer
    // proves the leave went through.
    expect(result).toEqual({ ok: true })
    expect(calls.forget).toBe(1)
    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()
  })

  it('drops a pending leave on a session reset', async () => {
    vi.useFakeTimers()
    const calls = useTimedOutMembership(() => [NAMED])
    const store = makeStore()
    await store.leaveRoom(ACCOUNT, NAMED.room_id)

    store.resetSession()
    await vi.advanceTimersByTimeAsync(WINDOW_MS)

    expect(store.pendingMembership(ACCOUNT, NAMED.room_id)).toBeNull()
    expect(calls.list).toBe(0)
  })
})

describe('roomMetadataPatch', () => {
  it('reads the observed name, topic and avatar shapes', () => {
    expect(
      roomMetadataPatch(stateEvent('m.room.name', { name: 'Ops' })),
    ).toEqual({ field: 'name', value: 'Ops' })
    expect(
      roomMetadataPatch(
        stateEvent('m.room.topic', {
          topic: 'a new topic',
          'm.topic': { 'm.text': [{ body: 'a new topic' }] },
        }),
      ),
    ).toEqual({ field: 'topic', value: 'a new topic' })
    expect(
      roomMetadataPatch(
        stateEvent('m.room.avatar', {
          url: 'mxc://hs/abc',
          info: { mimetype: 'image/png' },
        }),
      ),
    ).toEqual({ field: 'avatar_url', value: 'mxc://hs/abc' })
  })

  it('treats the observed cleared forms as null', () => {
    // Exactly what the server was seen to emit on a clear.
    expect(roomMetadataPatch(stateEvent('m.room.name', { name: '' }))).toEqual({
      field: 'name',
      value: null,
    })
    expect(
      roomMetadataPatch(stateEvent('m.room.avatar', { url: null })),
    ).toEqual({ field: 'avatar_url', value: null })
  })

  it('treats a missing key as unset, not as unchanged', () => {
    // A state event's content is the whole new state, so another client
    // clearing an avatar with `{}` means "no avatar", not "leave it alone".
    expect(roomMetadataPatch(stateEvent('m.room.avatar', {}))).toEqual({
      field: 'avatar_url',
      value: null,
    })
  })

  it('skips unrelated types and content-less events', () => {
    expect(roomMetadataPatch(stateEvent('m.room.join_rules', {}))).toBeNull()
    // Redacted: genuinely unknown, unlike an absent key within real content.
    expect(roomMetadataPatch(stateEvent('m.room.name', null))).toBeNull()
  })
})

describe('room settings (M19-W6)', () => {
  it('patches a live rename into the room list without a refresh', async () => {
    useTitleHandlers()
    const store = makeStore()
    await store.refresh()
    const named = () =>
      store.rooms.value.find((room) => room.room_id === NAMED.room_id)
    expect(named()?.name).toBe('Ops')

    // No `/v1/rooms` handler is added for a second call: if this needed a
    // refresh, msw's `onUnhandledRequest: 'error'` would not be the thing
    // that caught it — the assertion below would simply still read "Ops".
    store.noteTimelineEvent(stateEvent('m.room.name', { name: 'Operations' }))
    expect(named()?.name).toBe('Operations')

    store.noteTimelineEvent(stateEvent('m.room.topic', { topic: 'on call' }))
    expect(named()?.topic).toBe('on call')

    store.noteTimelineEvent(
      stateEvent('m.room.avatar', { url: 'mxc://hs/pic' }),
    )
    expect(named()?.avatar_url).toBe('mxc://hs/pic')

    store.noteTimelineEvent(stateEvent('m.room.avatar', { url: null }))
    expect(named()?.avatar_url).toBeNull()
  })

  it('does not let a metadata event bump room activity', async () => {
    useTitleHandlers()
    const store = makeStore()
    await store.refresh()
    const before = store.rooms.value.find(
      (room) => room.room_id === NAMED.room_id,
    )?.last_activity_ts
    store.noteTimelineEvent(stateEvent('m.room.name', { name: 'Operations' }))
    const after = store.rooms.value.find(
      (room) => room.room_id === NAMED.room_id,
    )
    expect(after?.last_activity_ts).toBe(before)
    expect(after?.name).toBe('Operations')
  })

  it('writes name, topic and avatar, and reports the server error code', async () => {
    useTitleHandlers()
    const store = makeStore()
    await store.refresh()
    const room = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}`
    const bodies: Record<string, unknown> = {}
    server.use(
      http.put(`${room}/name`, async ({ request }) => {
        bodies.name = await request.json()
        return HttpResponse.json({ data: {} })
      }),
      http.put(`${room}/topic`, async ({ request }) => {
        bodies.topic = await request.json()
        return HttpResponse.json({ data: {} })
      }),
      http.put(`${room}/avatar`, async ({ request }) => {
        bodies.avatar = await request.json()
        return HttpResponse.json({ data: {} })
      }),
      http.delete(`${room}/avatar`, () => HttpResponse.json({ data: {} })),
    )

    expect(
      await store.setRoomName(ACCOUNT, NAMED.room_id, 'Operations'),
    ).toEqual({ ok: true })
    expect(bodies.name).toEqual({ name: 'Operations' })
    // Empty string is the documented clear signal, not a skipped write.
    expect(await store.setRoomTopic(ACCOUNT, NAMED.room_id, '')).toEqual({
      ok: true,
    })
    expect(bodies.topic).toEqual({ topic: '' })
    expect(
      await store.setRoomAvatar(ACCOUNT, NAMED.room_id, 'upload-1'),
    ).toEqual({ ok: true })
    expect(bodies.avatar).toEqual({ upload_id: 'upload-1' })
    expect(await store.removeRoomAvatar(ACCOUNT, NAMED.room_id)).toEqual({
      ok: true,
    })
  })

  it('surfaces a forbidden write with its code so the caller can explain it', async () => {
    useTitleHandlers()
    const store = makeStore()
    await store.refresh()
    const room = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}`
    server.use(
      http.put(`${room}/name`, () =>
        HttpResponse.json(
          { error: { code: 'forbidden', message: 'not permitted' } },
          { status: 403 },
        ),
      ),
    )
    const result = await store.setRoomName(ACCOUNT, NAMED.room_id, 'Nope')
    expect(result).toEqual({
      ok: false,
      message: 'not permitted',
      code: 'forbidden',
    })
    // The write must not have been applied locally on the way out.
    expect(
      store.rooms.value.find((r) => r.room_id === NAMED.room_id)?.name,
    ).toBe('Ops')
  })
})

it('does not let a slow refresh overwrite a live metadata patch', async () => {
  // The exact sequence a save produces: the write returns, the client fires a
  // fallback refresh, the server has not caught up yet, and the live frame
  // arrives while that refresh is still in flight. Measured against a real
  // Axon, `/v1/rooms` needs ~400-600ms to report a new avatar, so the refresh
  // reliably reads a stale value.
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let call = 0
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      call += 1
      if (call === 2) {
        await held // the stale, in-flight refresh
      }
      // The server does not know about the new avatar yet, either time.
      return HttpResponse.json({ data: [NAMED, UNNAMED] })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  await store.refresh()

  const slow = store.refresh()
  store.noteTimelineEvent(
    stateEvent('m.room.avatar', { url: 'mxc://hs/fresh' }),
  )
  expect(
    store.rooms.value.find((r) => r.room_id === NAMED.room_id)?.avatar_url,
  ).toBe('mxc://hs/fresh')

  release?.()
  await slow

  // The refresh response predates the frame, so applying it wholesale would
  // erase the avatar the user just set and leave them wondering whether the
  // upload worked at all.
  expect(
    store.rooms.value.find((r) => r.room_id === NAMED.room_id)?.avatar_url,
  ).toBe('mxc://hs/fresh')
})

it('applies a display name that lands before the first list response', async () => {
  // The first fill racing the first load: `/v1/rooms` read the row before the
  // server wrote it, and the frame overtook the response. No later frame comes
  // for an unchanged name, so dropping this one leaves the room id up for the
  // whole session.
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      await held
      return HttpResponse.json({ data: [{ ...UNNAMED, display_name: null }] })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  const first = store.refresh()
  store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bob')
  release?.()
  await first

  expect(store.rooms.value[0].display_name).toBe('Bob')
  expect(roomTitle(store.rooms.value[0], store.titles.value)).toBe('Bob')
})

it('lets a response requested after a held display name win over it', async () => {
  // The server publishes after its write commits, so a request issued after
  // the frame already has that value or a newer one.
  let listed = 'Bobby'
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, () =>
      HttpResponse.json({ data: [{ ...UNNAMED, display_name: listed }] }),
    ),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bob')
  await store.refresh()
  expect(store.rooms.value[0].display_name).toBe('Bobby')

  // The held value is older than every later request, so it cannot resurface.
  listed = 'Robert'
  await store.refresh()
  expect(store.rooms.value[0].display_name).toBe('Robert')
})

it('keeps an equal display name frame over an older in-flight response', async () => {
  // The row already reads `Alice`, a refresh in flight read `Bob` before the
  // member renamed back, and the frame for the rename back says `Alice`.
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let call = 0
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      call += 1
      if (call === 2) {
        await held
        return HttpResponse.json({
          data: [{ ...UNNAMED, display_name: 'Bob' }],
        })
      }
      return HttpResponse.json({
        data: [{ ...UNNAMED, display_name: 'Alice' }],
      })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  await store.refresh()

  const slow = store.refresh()
  await vi.waitFor(() => expect(call).toBe(2))
  const before = store.rooms.value
  store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Alice')
  // Still no signal write for a value the row already shows.
  expect(store.rooms.value).toBe(before)
  release?.()
  await slow

  expect(store.rooms.value[0].display_name).toBe('Alice')
})

it('keeps a display name that lands during a refresh', async () => {
  // The first fill after an upgrade: the list loaded with `display_name: null`,
  // and the frame for a room overtakes a refresh that read the row before the
  // server wrote it.
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let call = 0
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      call += 1
      if (call === 2) {
        await held
      }
      return HttpResponse.json({ data: [{ ...UNNAMED, display_name: null }] })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  await store.refresh()

  const slow = store.refresh()
  await vi.waitFor(() => expect(call).toBe(2))
  store.noteDisplayName(ACCOUNT, UNNAMED.room_id, 'Bob')
  release?.()
  await slow

  expect(store.rooms.value[0].display_name).toBe('Bob')
  expect(roomTitle(store.rooms.value[0], store.titles.value)).toBe('Bob')
})

it('keeps tag and is_direct patches that land during a refresh', async () => {
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let call = 0
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      call += 1
      if (call === 2) {
        await held
      }
      return HttpResponse.json({ data: [{ ...NAMED, is_direct: false }] })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  await store.refresh()
  expect(store.confirmed.value).toBe(true)

  const slow = store.refresh()
  await vi.waitFor(() => expect(call).toBe(2))
  const key = roomKey(NAMED)
  store.assignRoomTags(key, [{ name: 'm.favourite', order: 0.25 }])
  store.applyAccountData(ACCOUNT, {
    roomId: null,
    eventType: 'm.direct',
    content: { '@bob:example.org': [NAMED.room_id] },
  })
  release?.()
  await slow

  const room = store.rooms.value.find(
    (entry) => entry.room_id === NAMED.room_id,
  )
  expect(room?.tags).toEqual([{ name: 'm.favourite', order: 0.25 }])
  expect(room?.is_direct).toBe(true)

  store.resetSession()
  expect(store.confirmed.value).toBe(false)
})

it('ignores a same-type state event under another state key', () => {
  // `m.room.name`/`topic`/`avatar` are singleton state: only the empty state
  // key is canonical. Anyone able to send state could otherwise rename or
  // re-avatar the room in every client that trusted the type alone.
  const spoof = {
    ...stateEvent('m.room.name', { name: 'Spoofed' }),
    state_key: '@mallory:hs',
  }
  expect(roomMetadataPatch(spoof)).toBeNull()
  const avatar = {
    ...stateEvent('m.room.avatar', { url: 'mxc://hs/evil' }),
    state_key: 'alt',
  }
  expect(roomMetadataPatch(avatar)).toBeNull()
  // A member event legitimately carries a user id and is not room metadata.
  const member = {
    ...stateEvent('m.room.member', { displayname: 'x' }),
    state_key: '@a:hs',
  }
  expect(roomMetadataPatch(member)).toBeNull()
})

it('leaves the app-wide error banner alone on a settings save', async () => {
  useTitleHandlers()
  const store = makeStore()
  await store.refresh()
  const room = `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent(NAMED.room_id)}`
  server.use(
    http.put(`${room}/name`, () =>
      HttpResponse.json(
        { error: { code: 'forbidden', message: 'nope' } },
        { status: 403 },
      ),
    ),
    http.put(`${room}/topic`, () => HttpResponse.json({ data: {} })),
  )

  // A pre-existing banner from something else entirely.
  store.error.value = 'The room list could not be loaded.'

  const failed = await store.setRoomName(ACCOUNT, NAMED.room_id, 'Nope')
  expect(failed.ok).toBe(false)
  // The failure is returned to the caller, which renders it inline; it must
  // not also seize the app-wide banner.
  expect(store.error.value).toBe('The room list could not be loaded.')

  const ok = await store.setRoomTopic(ACCOUNT, NAMED.room_id, 'fine')
  expect(ok.ok).toBe(true)
  // And a success must not clear somebody else's banner — the exact way a
  // two-field save used to erase its own first failure.
  expect(store.error.value).toBe('The room list could not be loaded.')
})

it('keeps only the live-patched field when a stale refresh lands', async () => {
  let release: (() => void) | undefined
  const held = new Promise<void>((resolve) => {
    release = resolve
  })
  let call = 0
  server.use(
    http.get(`${BASE_URL}/v1/rooms`, async () => {
      call += 1
      if (call === 2) {
        await held
        // This response is stale for the name, but carries a topic another
        // client set that has not reached this socket yet.
        return HttpResponse.json({
          data: [{ ...NAMED, topic: 'set elsewhere' }, UNNAMED],
        })
      }
      return HttpResponse.json({ data: [NAMED, UNNAMED] })
    }),
    http.get(
      `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/${encodeURIComponent('!dm:hs')}/members`,
      () => HttpResponse.json({ data: [] }),
    ),
  )
  const store = makeStore()
  await store.refresh()

  const slow = store.refresh()
  store.noteTimelineEvent(stateEvent('m.room.name', { name: 'Live Name' }))
  release?.()
  await slow

  const named = store.rooms.value.find((r) => r.room_id === NAMED.room_id)
  // The name was patched live and must survive the older response …
  expect(named?.name).toBe('Live Name')
  // … but the topic was not, so the response's newer value must stand rather
  // than being reverted along with it.
  expect(named?.topic).toBe('set elsewhere')
})

describe('room-list previews (issue #278)', () => {
  const previewStore = (options: RoomsStoreOptions) =>
    makeStore(undefined, options)

  /** A listed room whose newest message is `$e<n>`. */
  const listed = (n: number) => ({
    account_id: ACCOUNT,
    account_user_id: '@me:example.org',
    room_id: `!r${n}:hs`,
    name: `Room ${n}`,
    last_activity_ts: 10_000 - n,
    last_event_id: `$e${n}`,
    notification_count: 0,
    highlight_count: 0,
  })

  interface Asked {
    rooms: RoomRef[]
  }

  /**
   * Serve `rooms` as the list and answer each batch with `answer`, recording
   * what each batch asked for and how many were in flight at once.
   */
  function serve(
    rooms: unknown[],
    answer: (asked: Asked, call: number) => Response | Promise<Response>,
  ) {
    const asked: Asked[] = []
    let inFlight = 0
    let maxInFlight = 0
    server.use(
      http.get(`${BASE_URL}/v1/rooms`, () =>
        HttpResponse.json({ data: rooms }),
      ),
      http.post(`${BASE_URL}/v1/rooms/previews`, async ({ request }) => {
        const body = (await request.json()) as Asked
        asked.push(body)
        inFlight += 1
        maxInFlight = Math.max(maxInFlight, inFlight)
        try {
          return await answer(body, asked.length)
        } finally {
          inFlight -= 1
        }
      }),
    )
    return { asked, maxInFlight: () => maxInFlight }
  }

  const sleep = (ms: number) =>
    new Promise((resolve) => setTimeout(resolve, ms))

  it('reads every queued row in one batch, in row order, once per room', async () => {
    const rooms = [listed(0), listed(1), listed(2)]
    const { asked } = serve(rooms, () =>
      HttpResponse.json({
        data: [
          previewDto(rooms[0], {
            event_id: '$e0',
            sender_display_name: ' Bob ',
            body: '**this** is the [start](https://example.org)',
          }),
          previewDto(rooms[1], { event_id: '$e1', sender: '@carol:hs' }),
          // Only markup: nothing left to show once it is stripped.
          previewDto(rooms[2], { event_id: '$e2', body: '```\n```' }),
        ],
      }),
    )
    const store = previewStore({ previewBatchDelayMs: 0 })
    await store.refresh()

    for (const room of [...store.rooms.value, store.rooms.value[0]]) {
      store.hydratePreview(room)
    }

    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[1]))).toBeDefined(),
    )
    expect(asked).toEqual([
      {
        rooms: rooms.map(({ account_id, room_id }) => ({
          account_id,
          room_id,
        })),
      },
    ])
    expect(store.preview(roomKey(rooms[0]))).toEqual({
      eventId: '$e0',
      senderDisplay: 'Bob',
      body: 'this is the start',
    })
    // No display name: the user id's localpart, as the member list shows it.
    expect(store.preview(roomKey(rooms[1]))?.senderDisplay).toBe('@carol')
    expect(store.preview(roomKey(rooms[2]))).toBeUndefined()
    // The batch taught the store the senders' names for notifications too.
    expect(
      store.senderDisplay(ACCOUNT, rooms[0].room_id, '@bob:example.org'),
    ).toBe('Bob')
  })

  it('splits more than fifty rows into batches of fifty, sent one at a time', async () => {
    const rooms = Array.from({ length: 120 }, (_, n) => listed(n))
    const { asked, maxInFlight } = serve(rooms, async () => {
      await sleep(5)
      return HttpResponse.json({ data: [] })
    })
    const store = previewStore({ previewBatchDelayMs: 0 })
    await store.refresh()

    for (const room of store.rooms.value) {
      store.hydratePreview(room)
    }

    await vi.waitFor(() => expect(asked).toHaveLength(3))
    expect(asked.map((batch) => batch.rooms.length)).toEqual([50, 50, 20])
    expect(maxInFlight()).toBe(1)
  })

  it('drops an answer for a message that is no longer the newest', async () => {
    const rooms = [listed(0)]
    let store: ReturnType<typeof makeStore> | null = null
    let betweenReads: unknown = null
    const { asked } = serve(rooms, (_, call) => {
      if (call === 1) {
        // A newer message lands while the first read is out.
        store!.noteTimelineEvent(
          liveMessage('$new', '@dee:hs', 20_000, rooms[0].room_id),
        )
        return HttpResponse.json({
          data: [previewDto(rooms[0], { event_id: '$e0', body: 'old' })],
        })
      }
      // The first answer has been handled by now: it must not have replaced
      // the live message's preview.
      betweenReads = store!.preview(roomKey(rooms[0]))
      return HttpResponse.json({
        data: [
          previewDto(rooms[0], {
            event_id: '$new',
            sender: '@dee:hs',
            sender_display_name: 'Dee',
            body: 'Hello from live',
          }),
        ],
      })
    })
    store = previewStore({ previewBatchDelayMs: 0 })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])

    await vi.waitFor(() => expect(asked).toHaveLength(2))
    expect(betweenReads).toEqual({
      eventId: '$new',
      senderDisplay: '@dee',
      body: 'Hello from live',
    })
    await vi.waitFor(() =>
      expect(store!.preview(roomKey(rooms[0]))).toEqual({
        eventId: '$new',
        senderDisplay: 'Dee',
        body: 'Hello from live',
      }),
    )
  })

  it('holds a launch into a room until its page releases, then reads', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () =>
      HttpResponse.json({ data: [previewDto(rooms[0], { event_id: '$e0' })] }),
    )
    const store = previewStore({
      previewBatchDelayMs: 0,
      holdPreviewsAtStart: true,
      previewHoldMaxMs: 60_000,
    })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await sleep(30)
    expect(asked).toHaveLength(0)

    // The room page takes over the hold taken at start for it.
    const release = store.holdPreviews()
    await sleep(30)
    expect(asked).toHaveLength(0)

    release()
    await vi.waitFor(() => expect(asked).toHaveLength(1))
    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[0]))?.body).toBe('hello'),
    )
  })

  it('reads anyway once a hold has run past its cap', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () => HttpResponse.json({ data: [] }))
    const store = previewStore({
      previewBatchDelayMs: 0,
      previewHoldMaxMs: 80,
    })
    await store.refresh()

    const release = store.holdPreviews()
    store.hydratePreview(store.rooms.value[0])
    await sleep(20)
    expect(asked).toHaveLength(0)

    await vi.waitFor(() => expect(asked).toHaveLength(1))
    release()
  })

  it('falls back to per-row reads, four at a time, on a server without the route', async () => {
    const rooms = Array.from({ length: 6 }, (_, n) => listed(n))
    const { asked } = serve(
      rooms,
      () => new HttpResponse(null, { status: 405 }),
    )
    let inFlight = 0
    let maxInFlight = 0
    server.use(
      http.get(
        `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
        async ({ params }) => {
          inFlight += 1
          maxInFlight = Math.max(maxInFlight, inFlight)
          await sleep(10)
          inFlight -= 1
          const n = String(params.roomId).replace(/^!r(\d+):hs$/, '$1')
          return HttpResponse.json({
            data: {
              events: [
                {
                  ...liveMessage(`$e${n}`, '@bob:example.org'),
                  room_id: params.roomId,
                  body: `message ${n}`,
                  ...(n === '5' && {
                    content: {
                      msgtype: 'm.text',
                      body: 'message 5',
                      format: 'org.matrix.custom.html',
                      formatted_body: '<span data-mx-spoiler>message 5</span>',
                    },
                  }),
                },
              ],
              next_cursor: null,
            },
          })
        },
      ),
      http.get(`${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`, () =>
        HttpResponse.json({
          data: [
            {
              user_id: '@bob:example.org',
              membership: 'join',
              display_name: 'Bob',
            },
          ],
        }),
      ),
    )
    const store = previewStore({
      previewBatchDelayMs: 0,
      previewRetryDelaysMs: [10],
    })
    await store.refresh()

    for (const room of store.rooms.value.slice(0, 5)) {
      store.hydratePreview(room)
    }
    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[4]))?.body).toBe('message 4'),
    )
    // A row that asks after the fallback goes straight to the per-row read
    // and masks spoilers in the returned event.
    store.hydratePreview(store.rooms.value[5])
    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[5]))).toEqual({
        eventId: '$e5',
        senderDisplay: 'Bob',
        body: '(spoiler)',
      }),
    )
    // The first 405 and the one that settled it.
    expect(asked).toHaveLength(2)
    expect(maxInFlight).toBeLessThanOrEqual(4)
    expect(maxInFlight).toBeGreaterThan(1)
  })

  it('asks again after one 404 rather than reading per row for the session', async () => {
    const rooms = [listed(0), listed(1)]
    const { asked } = serve(rooms, (body, call) =>
      call % 2 === 1
        ? new HttpResponse(null, { status: 404 })
        : HttpResponse.json({
            data: body.rooms.map((room) =>
              previewDto(room, { event_id: room.room_id.replace('!r', '$e') }),
            ),
          }),
    )
    const store = previewStore({
      previewBatchDelayMs: 0,
      previewRetryDelaysMs: [10],
    })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[0]))?.body).toBe('hello'),
    )
    // A later 404 is a first one again, since a batch was answered in
    // between. Still batching: a per-row read would be a timeline request,
    // which has no handler here.
    store.hydratePreview(store.rooms.value[1])
    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[1]))?.body).toBe('hello'),
    )
    expect(asked).toHaveLength(4)
  })

  it('backs each request off by its own failures, in a batch that mixes them', async () => {
    const rooms = [listed(0), listed(1)]
    let store: ReturnType<typeof makeStore> | null = null
    let release: (() => void) | null = null
    const { asked } = serve(rooms, (_, call) => {
      if (call === 1) {
        // Room 1 asks for the first time while room 0's first read is out; a
        // hold keeps both queued until room 0 is back, so they share a batch.
        release = store!.holdPreviews()
        store!.hydratePreview(store!.rooms.value[1])
      }
      return call <= 2
        ? HttpResponse.json(
            { error: { code: 'unavailable', message: 'busy' } },
            { status: 503 },
          )
        : HttpResponse.json({ data: [] })
    })
    store = previewStore({
      previewBatchDelayMs: 0,
      previewRetryDelaysMs: [30, 400],
      previewHoldMaxMs: 60_000,
    })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() => expect(release).not.toBeNull())
    // Room 0's first retry comes due behind the hold.
    await sleep(100)
    expect(asked).toHaveLength(1)
    release!()
    // Every batch is kept, so wait for the last and read them in order.
    await vi.waitFor(() => expect(asked).toHaveLength(4))
    expect(
      asked.map((batch) => batch.rooms.map((room) => room.room_id)),
    ).toEqual([
      [rooms[0].room_id],
      // Room 0 back from its first retry, room 1 asking for the first time.
      [rooms[0].room_id, rooms[1].room_id],
      // That failed too: room 1 is on its first retry, 30 ms later ...
      [rooms[1].room_id],
      // ... and room 0 on its second, 400 ms later.
      [rooms[0].room_id],
    ])
  })

  it('sends a failed batch again after a delay', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, (_, call) =>
      call === 1
        ? HttpResponse.json(
            { error: { code: 'unavailable', message: 'busy' } },
            { status: 503 },
          )
        : HttpResponse.json({
            data: [previewDto(rooms[0], { event_id: '$e0' })],
          }),
    )
    const store = previewStore({
      previewBatchDelayMs: 0,
      previewRetryDelaysMs: [20],
    })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])

    await vi.waitFor(() =>
      expect(store.preview(roomKey(rooms[0]))?.body).toBe('hello'),
    )
    expect(asked).toHaveLength(2)
  })

  it('after the last retry, asks again only when the row does', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () =>
      HttpResponse.json(
        { error: { code: 'unavailable', message: 'busy' } },
        { status: 503 },
      ),
    )
    const store = previewStore({
      previewBatchDelayMs: 0,
      previewRetryDelaysMs: [],
    })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() => expect(asked).toHaveLength(1))
    await sleep(20)
    expect(asked).toHaveLength(1)

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() => expect(asked).toHaveLength(2))
  })

  it('a sign-out drops the previews still queued', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () => HttpResponse.json({ data: [] }))
    const store = previewStore({ previewBatchDelayMs: 20 })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    store.resetSession()
    await sleep(60)

    expect(asked).toHaveLength(0)
  })

  it('holds for a room page that mounts after the start hold ran out', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () => HttpResponse.json({ data: [] }))
    const store = previewStore({
      previewBatchDelayMs: 0,
      holdPreviewsAtStart: true,
      previewHoldMaxMs: 100,
    })
    await store.refresh()
    // Nothing waited behind the start hold before it ran out.
    await sleep(150)

    const release = store.holdPreviews()
    store.hydratePreview(store.rooms.value[0])
    await sleep(50)
    expect(asked).toHaveLength(0)

    release()
    await vi.waitFor(() => expect(asked).toHaveLength(1))
  })

  it("gives the room page a cap of its own, not what is left of the start hold's", async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () => HttpResponse.json({ data: [] }))
    const store = previewStore({
      previewBatchDelayMs: 0,
      holdPreviewsAtStart: true,
      previewHoldMaxMs: 200,
    })
    await store.refresh()
    await sleep(120)

    const release = store.holdPreviews()
    store.hydratePreview(store.rooms.value[0])
    // Past the start hold's cap, well inside the page's.
    await sleep(130)
    expect(asked).toHaveLength(0)

    await vi.waitFor(() => expect(asked).toHaveLength(1))
    release()
  })

  it('a sign-out drops the hold taken at start', async () => {
    const rooms = [listed(0)]
    const { asked } = serve(rooms, () => HttpResponse.json({ data: [] }))
    const store = previewStore({
      previewBatchDelayMs: 0,
      holdPreviewsAtStart: true,
      previewHoldMaxMs: 60_000,
    })
    // Launched into a room URL while signed out: the sign-in screen, not the
    // room page, is what shows, and that page takes its own hold later.
    store.resetSession()
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() => expect(asked).toHaveLength(1))
  })

  it('asks again for a room that left the list while its read was out', async () => {
    const rooms: unknown[] = [listed(0)]
    let store: ReturnType<typeof makeStore> | null = null
    const { asked } = serve(rooms, async (_, call) => {
      if (call === 1) {
        // Left, or dropped by a refresh, while the batch was out.
        rooms.length = 0
        await store!.refresh()
      }
      return HttpResponse.json({
        data: [previewDto(listed(0), { event_id: '$e0' })],
      })
    })
    store = previewStore({ previewBatchDelayMs: 0 })
    await store.refresh()

    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() => expect(asked).toHaveLength(1))
    await sleep(20)
    expect(store.rooms.value).toHaveLength(0)
    expect(store.preview(roomKey(listed(0)))).toBeUndefined()

    // Back, with the same newest message: its row asks again.
    rooms.push(listed(0))
    await store.refresh()
    store.hydratePreview(store.rooms.value[0])
    await vi.waitFor(() =>
      expect(store!.preview(roomKey(listed(0)))?.body).toBe('hello'),
    )
    expect(asked).toHaveLength(2)
  })

  describe('naming a live sender on a server without the route', () => {
    /**
     * Serve `rooms`, answer the first batch with a preview of room 0 by Carol
     * (so the store learns her name) and the next two with a 405, and hold
     * room 0's member list until `releaseRoster`. A fourth batch, from a
     * later session, gets Bob's message under the name Robert.
     */
    function serveWithoutRoute(rooms: ReturnType<typeof listed>[]) {
      const { asked } = serve(rooms, (_, call) =>
        call === 2 || call === 3
          ? new HttpResponse(null, { status: 405 })
          : HttpResponse.json({
              data: [
                call === 1
                  ? previewDto(rooms[0], {
                      event_id: '$e0',
                      sender: '@carol:hs',
                      sender_display_name: 'Carol',
                    })
                  : previewDto(rooms[0], {
                      event_id: '$bob',
                      sender_display_name: 'Robert',
                      body: 'Hello from live',
                    }),
              ],
            }),
      )
      let releaseRoster!: () => void
      const rosterHeld = new Promise<void>((resolve) => {
        releaseRoster = resolve
      })
      const rosterReads: string[] = []
      server.use(
        http.get(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/timeline`,
          () => HttpResponse.json({ data: { events: [], next_cursor: null } }),
        ),
        http.get(
          `${BASE_URL}/v1/accounts/${ACCOUNT}/rooms/:roomId/members`,
          async ({ params }) => {
            rosterReads.push(String(params.roomId))
            if (params.roomId === rooms[0].room_id) {
              await rosterHeld
            }
            return HttpResponse.json({
              data: [
                {
                  user_id: '@bob:example.org',
                  membership: 'join',
                  display_name: 'Bob',
                },
              ],
            })
          },
        ),
      )
      return { asked, rosterReads, releaseRoster }
    }

    /** Learn Carol's name in room 0, then find the route missing via room 1. */
    async function fallBack(
      store: ReturnType<typeof makeStore>,
      rosterReads: string[],
    ) {
      await store.refresh()
      store.hydratePreview(store.rooms.value[0])
      await vi.waitFor(() =>
        expect(store.preview(roomKey(listed(0)))).toBeDefined(),
      )
      store.hydratePreview(store.rooms.value[1])
      // Room 1's per-row read: the store has switched over.
      await vi.waitFor(() => expect(rosterReads).toContain(listed(1).room_id))
    }

    it('does not name a message a newer one has replaced', async () => {
      const rooms = [listed(0), listed(1)]
      const { rosterReads, releaseRoster } = serveWithoutRoute(rooms)
      const store = previewStore({
        previewBatchDelayMs: 0,
        previewRetryDelaysMs: [10],
      })
      await fallBack(store, rosterReads)

      // Bob is not named yet: his message reads the member list.
      store.noteTimelineEvent(
        liveMessage('$bob', '@bob:example.org', 20_000, rooms[0].room_id),
      )
      await vi.waitFor(() => expect(rosterReads).toContain(rooms[0].room_id))
      // Carol is: her newer message shows at once.
      store.noteTimelineEvent(
        liveMessage('$carol', '@carol:hs', 20_001, rooms[0].room_id),
      )
      expect(store.preview(roomKey(rooms[0]))?.eventId).toBe('$carol')

      releaseRoster()
      await sleep(20)
      expect(store.preview(roomKey(rooms[0]))).toEqual({
        eventId: '$carol',
        senderDisplay: 'Carol',
        body: 'Hello from live',
      })
    })

    it("does not name the next session's preview after a sign-out", async () => {
      const rooms = [listed(0), listed(1)]
      const { rosterReads, releaseRoster } = serveWithoutRoute(rooms)
      const store = previewStore({
        previewBatchDelayMs: 0,
        previewRetryDelaysMs: [10],
      })
      await fallBack(store, rosterReads)

      store.noteTimelineEvent(
        liveMessage('$bob', '@bob:example.org', 20_000, rooms[0].room_id),
      )
      await vi.waitFor(() => expect(rosterReads).toContain(rooms[0].room_id))
      store.resetSession()

      // The next session lists Bob's message and reads its own preview.
      rooms[0] = { ...rooms[0], last_event_id: '$bob' }
      await store.refresh()
      store.hydratePreview(store.rooms.value[0])
      await vi.waitFor(() =>
        expect(store.preview(roomKey(rooms[0]))?.senderDisplay).toBe('Robert'),
      )

      // The previous session's member list lands only now.
      releaseRoster()
      await sleep(20)
      expect(store.preview(roomKey(rooms[0]))).toEqual({
        eventId: '$bob',
        senderDisplay: 'Robert',
        body: 'Hello from live',
      })
    })
  })
})
